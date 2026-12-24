//! Object content checks shared by `mktag`, `fsck` and `transfer.fsckObjects`.
//!
//! Each check walks the object body the way upstream `fsck.c` does and reports message ids
//! through [`Options`], so callers decide which severities abort.

mod blob;
mod commit;
mod dotname;
mod policy;
mod tree;

use std::collections::BTreeSet;
use std::fmt;

use crate::Result as CoreResult;
use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Notices, Object};
use crate::oid::Oid;
use crate::refname::{self, RefNameOptions};

pub use policy::{MsgId, MsgType, Options};
pub(crate) use tree::RawEntries;

/// One problem found in object content, after the configured severity is applied.
#[derive(Clone, Copy, Debug)]
pub struct Problem<'a> {
    /// The object that was checked, when the caller named it.
    pub oid: Option<&'a Oid>,
    /// The upstream camelCase message id.
    pub id: MsgId,
    /// The severity passed to the caller: always [`MsgType::Warn`] or [`MsgType::Error`].
    pub msg_type: MsgType,
    /// The text upstream prints after `msg-id: `.
    pub message: &'a [u8],
}

/// The reporter stopped the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aborted;

/// What a checked tag points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagTarget {
    /// The object id named by the `object` line.
    pub oid: Oid,
    /// The type named by the `type` line, or `None` when a configured ignore accepted a bad type.
    pub kind: Option<ObjectKind>,
}

/// A reported problem's callback result: whether checking must stop.
type Report<'a> = &'a mut dyn FnMut(&Problem<'_>) -> bool;

struct Reporter<'a> {
    options: &'a Options,
    oid: Option<&'a Oid>,
    callback: Report<'a>,
}

impl fmt::Debug for Reporter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reporter").field("oid", &self.oid).finish_non_exhaustive()
    }
}

impl Reporter<'_> {
    fn report(&mut self, id: MsgId, message: &[u8]) -> bool {
        if self.options.skipped(self.oid) {
            return false;
        }
        let Some(msg_type) = self.options.effective_type(id) else {
            return false;
        };
        let problem = Problem { oid: self.oid, id, msg_type, message };
        (self.callback)(&problem)
    }
}

/// Files of one kind that trees name: their content is checked when it is seen after the
/// tree, or else at the end.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Queue {
    found: BTreeSet<Oid>,
    done: BTreeSet<Oid>,
}

/// Checks a set of objects that are given one at a time, in any order.
#[derive(Clone, Debug)]
pub struct Checker {
    options: Options,
    notices: Notices,
    modules: Queue,
    attributes: Queue,
}

impl Checker {
    /// Reports of undecodable trees go to `notices`, ahead of the problem they lead to.
    pub fn new(options: Options, notices: Notices) -> Self {
        Self { options, notices, modules: Queue::default(), attributes: Queue::default() }
    }

    /// Checks one object and returns whether `report` counted an error. `data` is None for a
    /// blob that is too large to hold in memory. Upstream `fsck_buffer`.
    ///
    /// # Errors
    ///
    /// Fails when the object needs a check that does not exist yet.
    pub fn check(
        &mut self,
        oid: &Oid,
        kind: ObjectKind,
        data: Option<&[u8]>,
        report: &mut dyn FnMut(&Problem<'_>) -> bool,
    ) -> CoreResult<bool> {
        let content = data.unwrap_or_default();
        let mut reporter = Reporter { options: &self.options, oid: Some(oid), callback: report };
        match kind {
            ObjectKind::Tree => {
                let found =
                    tree::Found { modules: &mut self.modules.found, attributes: &mut self.attributes.found };
                Ok(tree::check(content, &mut reporter, found, &self.notices))
            }
            ObjectKind::Commit => Ok(commit::check(content, &mut reporter)),
            ObjectKind::Tag => {
                Ok(fsck_tag_standalone(content, &self.options, Some(oid), reporter.callback).is_err())
            }
            ObjectKind::Blob => self.check_blob(oid, data, report),
        }
    }

    fn check_blob(
        &mut self,
        oid: &Oid,
        data: Option<&[u8]>,
        report: &mut dyn FnMut(&Problem<'_>) -> bool,
    ) -> CoreResult<bool> {
        if self.options.skipped(Some(oid)) {
            return Ok(false);
        }
        let mut reporter = Reporter { options: &self.options, oid: Some(oid), callback: report };
        let mut failed = false;
        if self.modules.found.contains(oid) {
            self.modules.done.insert(*oid);
            failed |= blob::check_modules(data, &mut reporter)?;
        }
        if self.attributes.found.contains(oid) {
            self.attributes.done.insert(*oid);
            failed |= blob::check_attributes(data, &mut reporter);
        }
        Ok(failed)
    }

    /// Whether a special file was named by a tree and not seen since.
    pub fn has_queued(&self) -> bool {
        self.modules.found != self.modules.done || self.attributes.found != self.attributes.done
    }

    /// Checks the special files that are still open. `read` gives an object, or None when
    /// there is none. Upstream `fsck_finish`.
    ///
    /// # Errors
    ///
    /// Passes on what `read` returns, and fails like [`Self::check`].
    pub fn finish(
        &mut self,
        read: &mut dyn FnMut(&Oid) -> CoreResult<Option<Object>>,
        report: &mut dyn FnMut(&Problem<'_>) -> bool,
    ) -> CoreResult<bool> {
        let open = |queue: &Queue| queue.found.difference(&queue.done).copied().collect::<Vec<_>>();
        let modules = (open(&self.modules), MsgId::GitmodulesMissing, MsgId::GitmodulesBlob, ".gitmodules");
        let attributes =
            (open(&self.attributes), MsgId::GitattributesMissing, MsgId::GitattributesBlob, ".gitattributes");
        let mut failed = false;
        for (oids, missing, wrong_type, name) in [modules, attributes] {
            for oid in oids {
                let found = read(&oid)?;
                if let Some(Object { kind: ObjectKind::Blob, data }) = &found {
                    failed |= self.check_blob(&oid, Some(data), report)?;
                    continue;
                }
                let mut reporter = Reporter { options: &self.options, oid: Some(&oid), callback: report };
                failed |= match found {
                    None => reporter.report(missing, format!("unable to read {name} blob").as_bytes()),
                    Some(_) => reporter.report(wrong_type, format!("non-blob found at {name}").as_bytes()),
                };
            }
        }
        self.modules = Queue::default();
        self.attributes = Queue::default();
        Ok(failed)
    }
}

/// Records a problem as the line upstream prints for it, and returns whether it is an error.
/// Upstream `fsck_objects_error_function`.
pub fn record(notices: &Notices, problem: &Problem<'_>) -> bool {
    let oid = problem.oid.map_or_else(String::new, Oid::to_string);
    let text = message([
        &"object " as _,
        &oid as _,
        &": " as _,
        &problem.id.name() as _,
        &": " as _,
        &problem.message as _,
    ]);
    if problem.msg_type == MsgType::Warn {
        notices.warning(text);
        return false;
    }
    notices.error(text);
    true
}

/// Checks a tag object's own format and header fields, as upstream `fsck_tag_standalone`.
///
/// Returns the tagged object and type when the reporter accepts every problem, or [`Aborted`]
/// when it stops. The callback receives problems in upstream order; returning `true` stops,
/// except that a later accepted problem in the same tag can overwrite an earlier abort result,
/// matching upstream's flow.
pub fn fsck_tag_standalone(
    data: &[u8],
    options: &Options,
    oid: Option<&Oid>,
    report: &mut dyn FnMut(&Problem<'_>) -> bool,
) -> std::result::Result<TagTarget, Aborted> {
    let mut reporter = Reporter { options, oid, callback: report };
    if verify_headers(data, &mut reporter) {
        return Err(Aborted);
    }

    let hex_len = options.hash().hex_len();
    let mut tagged_oid = Oid::null(options.hash());
    let mut tagged_kind = None;
    let mut i = 0usize;
    let ret;

    if i >= data.len() || !data[i..].starts_with(b"object ") {
        let abort = reporter.report(MsgId::MissingObject, b"invalid format - expected 'object' line");
        return finish(abort, tagged_oid, tagged_kind);
    }
    i += 7;
    let parsed = (i + hex_len < data.len() && data[i + hex_len] == b'\n')
        .then(|| Oid::from_hex(options.hash(), &data[i..i + hex_len]))
        .flatten();
    if let Some(parsed) = parsed {
        tagged_oid = parsed;
        i += hex_len + 1;
    } else {
        let abort = reporter.report(MsgId::BadObjectSha1, b"invalid 'object' line format - bad sha1");
        if abort {
            return Err(Aborted);
        }
        i = next_line_start(data, i);
    }

    if i >= data.len() || !data[i..].starts_with(b"type ") {
        let abort = reporter.report(MsgId::MissingTypeEntry, b"invalid format - expected 'type' line");
        return finish(abort, tagged_oid, tagged_kind);
    }
    i += 5;
    let Some(eol) = newline_in(data, i) else {
        let abort = reporter.report(MsgId::MissingType, b"invalid format - unexpected end after 'type' line");
        return finish(abort, tagged_oid, tagged_kind);
    };
    match ObjectKind::from_name(&data[i..eol]) {
        Some(kind) => tagged_kind = Some(kind),
        None => {
            let abort = reporter.report(MsgId::BadType, b"invalid 'type' value");
            if abort {
                return Err(Aborted);
            }
        }
    }
    i = eol + 1;

    if i >= data.len() || !data[i..].starts_with(b"tag ") {
        let abort = reporter.report(MsgId::MissingTagEntry, b"invalid format - expected 'tag' line");
        return finish(abort, tagged_oid, tagged_kind);
    }
    i += 4;
    let Some(eol) = newline_in(data, i) else {
        let abort = reporter.report(MsgId::MissingTag, b"invalid format - unexpected end after 'type' line");
        return finish(abort, tagged_oid, tagged_kind);
    };
    let name = &data[i..eol];
    let mut full = b"refs/tags/".to_vec();
    full.extend_from_slice(name);
    if !refname::check_refname_format(&full, RefNameOptions::default()) {
        let mut text = b"invalid 'tag' name: ".to_vec();
        text.extend_from_slice(name);
        let abort = reporter.report(MsgId::BadTagName, &text);
        if abort {
            return Err(Aborted);
        }
    }
    i = eol + 1;

    if i >= data.len() || !data[i..].starts_with(b"tagger ") {
        ret = reporter.report(
            MsgId::MissingTaggerEntry,
            b"invalid format - expected 'tagger' line",
        );
        if ret {
            return Err(Aborted);
        }
    } else {
        i += 7;
        let (next, abort) = fsck_ident(data, i, &mut reporter);
        i = next;
        ret = abort;
    }

    if i < data.len()
        && (data[i..].starts_with(b"gpgsig ") || data[i..].starts_with(b"gpgsig-sha256 "))
    {
        i += if data[i..].starts_with(b"gpgsig ") { 7 } else { 14 };
        let Some(eol) = newline_in(data, i) else {
            let abort = reporter.report(
                MsgId::BadGpgsig,
                b"invalid format - unexpected end after 'gpgsig' or 'gpgsig-sha256' line",
            );
            return finish(abort, tagged_oid, tagged_kind);
        };
        i = eol + 1;
        while i < data.len() && data[i] == b' ' {
            let Some(eol) = newline_in(data, i) else {
                let abort = reporter.report(
                    MsgId::BadHeaderContinuation,
                    b"invalid format - unexpected end in 'gpgsig' or 'gpgsig-sha256' continuation line",
                );
                return finish(abort, tagged_oid, tagged_kind);
            };
            i = eol + 1;
        }
    }

    if i < data.len() && data[i] != b'\n' {
        let abort = reporter.report(
            MsgId::ExtraHeaderEntry,
            b"invalid format - extra header(s) after 'tagger'",
        );
        return finish(abort, tagged_oid, tagged_kind);
    }

    finish(ret, tagged_oid, tagged_kind)
}

fn finish(
    abort: bool,
    oid: Oid,
    kind: Option<ObjectKind>,
) -> std::result::Result<TagTarget, Aborted> {
    if abort {
        Err(Aborted)
    } else {
        Ok(TagTarget { oid, kind })
    }
}

/// Returns whether the reporter asked to stop. Upstream `verify_headers`.
fn verify_headers(data: &[u8], reporter: &mut Reporter<'_>) -> bool {
    for (i, &byte) in data.iter().enumerate() {
        match byte {
            0 => {
                let text = format!("unterminated header: NUL at offset {i}");
                return reporter.report(MsgId::NulInHeader, text.as_bytes());
            }
            b'\n' if data.get(i + 1) == Some(&b'\n') => return false,
            _ => {}
        }
    }
    if data.last() == Some(&b'\n') {
        return false;
    }
    reporter.report(MsgId::UnterminatedHeader, b"unterminated header")
}

fn newline_in(data: &[u8], from: usize) -> Option<usize> {
    let from = from.min(data.len());
    data[from..].iter().position(|&byte| byte == b'\n').map(|offset| from + offset)
}

fn next_line_start(data: &[u8], from: usize) -> usize {
    newline_in(data, from).map_or(data.len(), |eol| eol + 1)
}

/// Checks one identity line starting at `start` and returns the next line's offset and whether
/// the reporter stopped. Upstream `fsck_ident` updates the caller's cursor before reporting.
fn fsck_ident(data: &[u8], start: usize, reporter: &mut Reporter<'_>) -> (usize, bool) {
    let next = next_line_start(data, start);
    let end = data.len();
    let bad = |reporter: &mut Reporter<'_>, id: MsgId, message: &[u8]| {
        (next, reporter.report(id, message))
    };
    let mut p = start;

    if p >= end || data[p] == b'\n' {
        return bad(reporter, MsgId::MissingEmail, b"invalid author/committer line - missing email");
    }
    if data[p] == b'<' {
        return bad(
            reporter,
            MsgId::MissingNameBeforeEmail,
            b"invalid author/committer line - missing space before email",
        );
    }
    loop {
        if p >= end || data[p] == b'\n' {
            return bad(reporter, MsgId::MissingEmail, b"invalid author/committer line - missing email");
        }
        if data[p] == b'>' {
            return bad(reporter, MsgId::BadName, b"invalid author/committer line - bad name");
        }
        if data[p] == b'<' {
            break;
        }
        p += 1;
    }
    if p == 0 || data[p - 1] != b' ' {
        return bad(
            reporter,
            MsgId::MissingSpaceBeforeEmail,
            b"invalid author/committer line - missing space before email",
        );
    }
    p += 1;
    loop {
        if p >= end || data[p] == b'<' || data[p] == b'\n' {
            return bad(reporter, MsgId::BadEmail, b"invalid author/committer line - bad email");
        }
        if data[p] == b'>' {
            break;
        }
        p += 1;
    }
    p += 1;
    if p >= end || data[p] != b' ' {
        return bad(
            reporter,
            MsgId::MissingSpaceBeforeDate,
            b"invalid author/committer line - missing space before date",
        );
    }
    p += 1;
    while p < end && (data[p] == b' ' || data[p] == b'\t') {
        p += 1;
    }
    if p >= end || !data[p].is_ascii_digit() {
        return bad(reporter, MsgId::BadDate, b"invalid author/committer line - bad date");
    }
    if data[p] == b'0' && data.get(p + 1) != Some(&b' ') {
        return bad(
            reporter,
            MsgId::ZeroPaddedDate,
            b"invalid author/committer line - zero-padded date",
        );
    }
    let mut value = 0u64;
    let mut digits = 0usize;
    let mut overflow = false;
    while p < end && data[p].is_ascii_digit() {
        digits += 1;
        if digits > 23 {
            overflow = true;
        } else if !overflow {
            value = value.saturating_mul(10).saturating_add(u64::from(data[p] - b'0'));
            if value > i64::MAX as u64 {
                overflow = true;
            }
        }
        p += 1;
    }
    if overflow {
        return bad(
            reporter,
            MsgId::BadDateOverflow,
            b"invalid author/committer line - date causes integer overflow",
        );
    }
    if p >= end || data[p] != b' ' {
        return bad(reporter, MsgId::BadDate, b"invalid author/committer line - bad date");
    }
    p += 1;
    let zone_ok = p + 5 < end
        && matches!(data[p], b'+' | b'-')
        && data[p + 1..p + 5].iter().all(u8::is_ascii_digit)
        && data[p + 5] == b'\n';
    if !zone_ok {
        return bad(reporter, MsgId::BadTimezone, b"invalid author/committer line - bad time zone");
    }
    (next, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

    fn collect(data: &[u8], options: &Options) -> (Vec<(MsgId, MsgType)>, Result<TagTarget, Aborted>) {
        let mut seen = Vec::new();
        let result = fsck_tag_standalone(data, options, None, &mut |problem| {
            seen.push((problem.id, problem.msg_type));
            problem.msg_type == MsgType::Error
        });
        (seen, result)
    }

    fn attributes_tree(oid: &Oid) -> Vec<u8> {
        [&b"100644 .gitattributes\0"[..], oid.as_raw()].concat()
    }

    /// Checks objects in turn and returns the ids of the problems.
    fn problems(checker: &mut Checker, objects: &[(Oid, ObjectKind, &[u8])]) -> Vec<&'static str> {
        let mut seen = Vec::new();
        for (oid, kind, data) in objects {
            checker.check(oid, *kind, Some(data), &mut |problem| {
                seen.push(problem.id.name());
                true
            })
            .unwrap();
        }
        seen
    }

    #[test]
    fn special_files_are_checked_once_in_any_order() {
        let (hash, zero) = (HashKind::Sha1, Oid::null(HashKind::Sha1));
        let file = Oid::from_hex(hash, &[b'5'; 40]).unwrap();
        let tree = attributes_tree(&file);
        let long = vec![b'x'; 5000];
        let checker = || Checker::new(Options::new(hash, true), Notices::default());

        let mut after = checker();
        let objects = [(zero, ObjectKind::Tree, &tree[..]), (file, ObjectKind::Blob, &long[..])];
        assert_eq!(problems(&mut after, &objects), ["gitattributesLineLength"]);
        assert!(!after.has_queued());

        let mut before = checker();
        let objects = [(file, ObjectKind::Blob, &long[..]), (zero, ObjectKind::Tree, &tree[..])];
        assert!(problems(&mut before, &objects).is_empty());
        assert!(before.has_queued());
        let answers = [
            (Some(ObjectKind::Blob), "gitattributesLineLength"),
            (Some(ObjectKind::Tree), "gitattributesBlob"),
            (None, "gitattributesMissing"),
        ];
        for (kind, expected) in answers {
            let answer = |_: &Oid| Ok(kind.map(|kind| Object { kind, data: long.clone() }));
            let mut seen = Vec::new();
            let failed = before.clone().finish(&mut { answer }, &mut |problem| {
                assert_eq!(problem.oid, Some(&file));
                seen.push(problem.id.name());
                true
            });
            assert!(failed.unwrap());
            assert_eq!(seen, [expected]);
        }
    }

    #[test]
    fn valid_tag_reports_nothing_and_returns_target() {
        let data = b"object 1111111111111111111111111111111111111111\n\
type commit\n\
tag mytag\n\
tagger T A Gger <tagger@example.com> 1206478233 -0500\n";
        let (seen, result) = collect(data, &Options::new(HashKind::Sha1, true));
        assert!(seen.is_empty());
        assert_eq!(
            result.unwrap(),
            TagTarget {
                oid: Oid::from_hex(HashKind::Sha1, b"1111111111111111111111111111111111111111").unwrap(),
                kind: Some(ObjectKind::Commit),
            }
        );
    }

    #[test]
    fn tag_header_failures_use_upstream_ids_in_order() {
        let options = Options::new(HashKind::Sha1, true);
        let (seen, result) = collect(b"too short for a tag\n", &options);
        assert!(result.is_err());
        assert_eq!(seen, vec![(MsgId::MissingObject, MsgType::Error)]);

        let (seen, result) = collect(
            b"object zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n\
type tag\ntag mytag\ntagger . <> 0 +0000\n\n",
            &options,
        );
        assert!(result.is_err());
        assert_eq!(seen, vec![(MsgId::BadObjectSha1, MsgType::Error)]);

        let (seen, result) = collect(
            b"object 1111111111111111111111111111111111111111\n\
type nope\ntag mytag\ntagger . <> 0 +0000\n\n",
            &options,
        );
        assert!(result.is_err());
        assert_eq!(seen, vec![(MsgId::BadType, MsgType::Error)]);
    }

    #[test]
    fn info_messages_are_warnings_and_can_be_overridden() {
        let data = b"object 1111111111111111111111111111111111111111\n\
type commit\ntag my\ttag\ntagger . <> 0 +0000\n\n";
        let mut options = Options::new(HashKind::Sha1, true);
        let mut seen = Vec::new();
        let result = fsck_tag_standalone(data, &options, None, &mut |problem| {
            seen.push(problem.id);
            false
        });
        assert!(result.is_ok());
        assert_eq!(seen, vec![MsgId::BadTagName]);

        options.set_msg_type(MsgId::BadTagName, MsgType::Ignore);
        let mut seen = Vec::new();
        let result = fsck_tag_standalone(data, &options, None, &mut |problem| {
            seen.push(problem.id);
            true
        });
        assert!(result.is_ok());
        assert!(seen.is_empty());
    }

    #[test]
    fn malformed_tagger_can_be_followed_by_an_accepted_extra_header() {
        let data = b"object 1111111111111111111111111111111111111111\n\
type commit\ntag mytag\ntagger T A Gger <\n > 0 +0000\n\n";
        let mut options = Options::new(HashKind::Sha1, true);
        options.set_msg_type(MsgId::ExtraHeaderEntry, MsgType::Warn);
        let mut seen = Vec::new();
        let result = fsck_tag_standalone(data, &options, None, &mut |problem| {
            seen.push(problem.id);
            problem.msg_type == MsgType::Error
        });
        assert!(result.is_ok());
        assert_eq!(seen, vec![MsgId::BadEmail, MsgId::ExtraHeaderEntry]);

        let mut seen = Vec::new();
        let result = fsck_tag_standalone(data, &data_options(), None, &mut |problem| {
            seen.push(problem.id);
            true
        });
        assert!(result.is_err());
        assert_eq!(seen, vec![MsgId::BadEmail, MsgId::ExtraHeaderEntry]);
    }

    fn data_options() -> Options {
        let mut options = Options::new(HashKind::Sha1, true);
        options.set_msg_type(MsgId::ExtraHeaderEntry, MsgType::Warn);
        options
    }

    #[test]
    fn date_and_timezone_checks_match_the_tag_rules() {
        let options = Options::new(HashKind::Sha1, true);
        for (line, id) in [
            ("tagger T A Gger <tagger@example.com>  \n", MsgId::BadDate),
            (
                "tagger T A Gger <tagger@example.com> Tue Mar 25 15:47:44 2008\n",
                MsgId::BadDate,
            ),
            ("tagger T A Gger <tagger@example.com> 1206478233 GMT\n", MsgId::BadTimezone),
            ("tagger T A Gger <tagger@example.com> 1206478233 +  30\n", MsgId::BadTimezone),
            ("tagger T A Gger <>\n", MsgId::MissingSpaceBeforeDate),
        ] {
            let mut data = b"object 1111111111111111111111111111111111111111\n\
type commit\ntag mytag\n"
                .to_vec();
            data.extend_from_slice(line.as_bytes());
            let (seen, _) = collect(&data, &options);
            assert_eq!(seen.first().map(|(seen_id, _)| *seen_id), Some(id), "{line}");
        }
        let data = b"object 1111111111111111111111111111111111111111\n\
type commit\ntag mytag\ntagger T A Gger <tagger@example.com> 1206478233 -1430\n\n";
        let (seen, result) = collect(data, &options);
        assert!(seen.is_empty());
        assert!(result.is_ok());
    }
}
