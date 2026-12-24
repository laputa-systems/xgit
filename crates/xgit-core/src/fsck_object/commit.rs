use crate::oid::Oid;

use super::{MsgId, Reporter, fsck_ident, next_line_start, verify_headers};

/// Returns whether the reporter stopped the check. Upstream `fsck_commit`.
pub(super) fn check(data: &[u8], reporter: &mut Reporter<'_>) -> bool {
    if verify_headers(data, reporter) {
        return true;
    }
    if !data.starts_with(b"tree ") {
        return reporter.report(MsgId::MissingTree, b"invalid format - expected 'tree' line");
    }
    let (mut at, valid) = id_line(data, b"tree ".len(), reporter);
    if !valid && reporter.report(MsgId::BadTreeSha1, b"invalid 'tree' line format - bad sha1") {
        return true;
    }
    while data[at..].starts_with(b"parent ") {
        let (next, valid) = id_line(data, at + b"parent ".len(), reporter);
        if !valid && reporter.report(MsgId::BadParentSha1, b"invalid 'parent' line format - bad sha1") {
            return true;
        }
        at = next;
    }
    let mut authors = 0;
    while data[at..].starts_with(b"author ") {
        authors += 1;
        let (next, stopped) = fsck_ident(data, at + b"author ".len(), reporter);
        if stopped {
            return true;
        }
        at = next;
    }
    let stopped = match authors {
        0 => reporter.report(MsgId::MissingAuthor, b"invalid format - expected 'author' line"),
        1 => false,
        _ => reporter.report(MsgId::MultipleAuthors, b"invalid format - multiple 'author' lines"),
    };
    if stopped {
        return true;
    }
    if !data[at..].starts_with(b"committer ") {
        return reporter.report(MsgId::MissingCommitter, b"invalid format - expected 'committer' line");
    }
    if fsck_ident(data, at + b"committer ".len(), reporter).1 {
        return true;
    }
    data.contains(&0) && reporter.report(MsgId::NulInCommit, b"NUL byte in the commit object body")
}

/// Where the next line starts, and whether this one is an object id and nothing else.
fn id_line(data: &[u8], start: usize, reporter: &Reporter<'_>) -> (usize, bool) {
    let hash = reporter.options.hash();
    let end = start + hash.hex_len();
    let valid = data.get(end) == Some(&b'\n') && Oid::from_hex(hash, &data[start..end]).is_some();
    (if valid { end + 1 } else { next_line_start(data, start) }, valid)
}

#[cfg(test)]
mod tests {
    use super::super::{MsgType, Options, Problem};
    use super::*;
    use crate::oid::HashKind;

    fn problems(data: &[u8], hash: HashKind) -> Vec<&'static str> {
        let options = Options::new(hash, true);
        let mut seen = Vec::new();
        let mut callback = |problem: &Problem<'_>| {
            seen.push(problem.id.name());
            problem.msg_type == MsgType::Error
        };
        check(data, &mut Reporter { options: &options, oid: None, callback: &mut callback });
        seen
    }

    #[test]
    fn headers_are_checked_in_order() {
        let who = "A <a@x> 1 +0000";
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let id = "1".repeat(hash.hex_len());
            let cases = [
                (format!("tree {id}\nauthor {who}\ncommitter {who}\n\nm\n"), None),
                (format!("tree {id}\nparent {id}\nparent {id}\nauthor {who}\ncommitter {who}\n"), None),
                (format!("author {who}\n"), Some("missingTree")),
                (format!("tree {}\n", &id[1..]), Some("badTreeSha1")),
                (format!("tree {id}\nparent {id}x\n"), Some("badParentSha1")),
                (format!("tree {id}\ncommitter {who}\n"), Some("missingAuthor")),
                (format!("tree {id}\nauthor {who}\nauthor {who}\ncommitter {who}\n"), Some("multipleAuthors")),
                (format!("tree {id}\nauthor {who}\n\n"), Some("missingCommitter")),
                (format!("tree {id}\nauthor A a@x 1 +0000\n"), Some("missingEmail")),
                (format!("tree {id}\nauthor {who}\ncommitter A <a@x> 1\n"), Some("badDate")),
                (format!("tree {id}\nauthor {who}"), Some("unterminatedHeader")),
                (format!("tree {id}\0\n"), Some("nulInHeader")),
                (format!("tree {id}\nauthor {who}\ncommitter {who}\n\na\0b\n"), Some("nulInCommit")),
            ];
            for (data, expected) in cases {
                assert_eq!(problems(data.as_bytes(), hash), expected.as_slice(), "{data}");
            }
        }
    }
}
