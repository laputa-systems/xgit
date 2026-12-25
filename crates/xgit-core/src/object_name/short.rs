use crate::ctype;
use crate::date;
use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Commit, Notice, Object, ReadResult, Tag};
use crate::oid::{HashKind, Oid};
use crate::packidx::OidPrefix;
use crate::{Error, Result};

use super::revision::{How, unless_damaged};
use super::{Hint, Lookup, ObjectNames};

/// The fewest digits that can name an object.
const MIN_DIGITS: usize = 4;

impl ObjectNames<'_> {
    /// The object whose id starts with `name`. When there are several, the hint may choose one.
    /// Upstream `get_short_oid`.
    pub(super) fn short_id(&self, name: &[u8], how: How) -> Result<Lookup> {
        if name.len() < MIN_DIGITS {
            return Ok(Lookup::Missing);
        }
        if let Some(oid) = self.longer_than_an_id(name)? {
            return Ok(Lookup::Found(oid));
        }
        let hashes = [Some(self.odb.hash()), self.odb.compat().filter(|_| how.any_hash)];
        let prefixes = hashes.into_iter().flatten().filter_map(|hash| OidPrefix::from_hex(hash, name));
        let prefixes: Vec<OidPrefix> = prefixes.collect();
        let candidates = || -> Result<Vec<Oid>> {
            let found = prefixes.iter().map(|prefix| self.odb.with_prefix(prefix));
            Ok(found.collect::<ReadResult<Vec<_>>>()?.concat())
        };
        let mut found = candidates()?;
        if found.is_empty() && !prefixes.is_empty() {
            self.odb.look_for_new_packs()?;
            found = candidates()?;
        }
        let candidates = found;
        match candidates[..] {
            [] => return Ok(Lookup::Missing),
            [only] => return Ok(Lookup::Found(only)),
            _ => {}
        }
        let hint = if how.hint == Hint::Any { self.default_hint()? } else { how.hint };
        let mut fitting = Vec::new();
        for oid in &candidates {
            if self.fits(oid, hint)? {
                fitting.push(*oid);
            }
        }
        if let [only] = fitting[..] {
            return Ok(Lookup::Found(only));
        }
        if !how.quiet {
            let shown = if fitting.is_empty() { candidates } else { fitting };
            self.explain_ambiguity(name, shown)?;
        }
        Ok(Lookup::Ambiguous)
    }

    /// Upstream ignores digits after the full id of a packed object, and zeros after that of a
    /// loose one.
    fn longer_than_an_id(&self, name: &[u8]) -> Result<Option<Oid>> {
        let Some((id, more)) = name.split_at_checked(self.odb.hash().hex_len()) else { return Ok(None) };
        let is_longer = !more.is_empty() && name.len() <= HashKind::Sha256.hex_len();
        if !is_longer || !more.iter().all(u8::is_ascii_hexdigit) {
            return Ok(None);
        }
        let Some(oid) = Oid::from_hex(self.odb.hash(), id) else { return Ok(None) };
        let is_padded = more.iter().all(|&digit| digit == b'0');
        let is_found = self.odb.packed(&oid)? || (is_padded && self.odb.exists(&oid)?);
        Ok(is_found.then_some(oid))
    }

    fn default_hint(&self) -> Result<Hint> {
        let Some(value) = self.repository.config.string("core.disambiguate")? else { return Ok(Hint::Any) };
        match value.to_ascii_lowercase().as_slice() {
            b"none" => Ok(Hint::Any),
            b"commit" => Ok(Hint::Commit),
            b"committish" => Ok(Hint::Committish),
            b"tree" => Ok(Hint::Tree),
            b"treeish" => Ok(Hint::Treeish),
            b"blob" => Ok(Hint::Blob),
            _ => Err(Error::Fatal(message([&"unknown hint type for 'core.disambiguate': " as _, &value as _]))),
        }
    }

    fn fits(&self, oid: &Oid, hint: Hint) -> Result<bool> {
        if hint == Hint::Any {
            return Ok(true);
        }
        let Some(info) = unless_damaged(self.odb.info(oid))? else { return Ok(false) };
        let through_tags = matches!(hint, Hint::Committish | Hint::Treeish);
        let mut kind = info.kind;
        if kind == ObjectKind::Tag && through_tags {
            let Some((_, object)) = self.peel(oid, None)? else { return Ok(false) };
            kind = object.kind;
        }
        Ok(match hint {
            Hint::Any => true,
            Hint::Commit | Hint::Committish => kind == ObjectKind::Commit,
            Hint::Tree => kind == ObjectKind::Tree,
            Hint::Treeish => matches!(kind, ObjectKind::Tree | ObjectKind::Commit),
            Hint::Blob => kind == ObjectKind::Blob,
        })
    }

    /// Lists the candidates: tags, commits, trees, then blobs.
    fn explain_ambiguity(&self, name: &[u8], candidates: Vec<Oid>) -> Result<()> {
        let notices = self.refs.notices();
        let earlier = notices.take();
        let result = self.explain_ambiguity_into(notices, name, candidates);
        let generated = notices.take();
        for notice in earlier {
            notices.push(notice);
        }
        for notice in generated {
            notices.push(adapt_inflate_notice(notice));
        }
        result
    }

    fn explain_ambiguity_into(
        &self,
        notices: &crate::odb::Notices,
        name: &[u8],
        candidates: Vec<Oid>,
    ) -> Result<()> {
        let lower = name.to_ascii_lowercase();
        notices.error(message([&"short object ID " as _, &lower as _, &" is ambiguous" as _]));
        let mut ranked = Vec::new();
        for oid in candidates {
            let kind = unless_damaged(self.odb.info(&oid))?.map(|info| info.kind);
            let rank = match kind {
                None => 0u8,
                Some(ObjectKind::Tag) => 1,
                Some(ObjectKind::Commit) => 2,
                Some(ObjectKind::Tree) => 3,
                Some(ObjectKind::Blob) => 4,
            };
            ranked.push((rank, oid));
        }
        ranked.sort_by_key(|&(rank, oid)| (rank, oid));
        let mut advice = b"The candidates are:\n".to_vec();
        for (_, oid) in ranked {
            let kind = unless_damaged(self.odb.info(&oid))?.map(|info| info.kind);
            let short = &oid.to_string()[..self.default_digits(&oid)?];
            advice.extend_from_slice(format!("  {short} ").as_bytes());
            match kind {
                None => advice.extend_from_slice(b"[bad object]"),
                Some(kind @ (ObjectKind::Tree | ObjectKind::Blob)) => {
                    advice.extend_from_slice(kind.name().as_bytes());
                }
                Some(ObjectKind::Commit | ObjectKind::Tag) => {
                    if let Some(object) = self.odb.read(&oid)? {
                        advice.extend(describe(&oid, &object)?);
                    }
                }
            }
            advice.push(b'\n');
        }
        advice.pop();
        notices.hint(advice);
        Ok(())
    }

    /// How many digits of an id upstream shows here, by `core.abbrev`.
    fn default_digits(&self, oid: &Oid) -> Result<usize> {
        let full = oid.kind().hex_len();
        let Some(entry) = self.repository.config.get("core.abbrev") else { return self.auto_digits(oid) };
        let value = entry.string()?;
        if value.eq_ignore_ascii_case(b"auto") {
            return self.auto_digits(oid);
        }
        if [&b"no"[..], b"off", b"false", b""].iter().any(|no| value.eq_ignore_ascii_case(no)) {
            return Ok(full);
        }
        let digits = usize::try_from(entry.integer()?).unwrap_or(0);
        if digits < MIN_DIGITS {
            return Err(Error::fatal(format!("abbrev length out of range: {}", entry.integer()?)));
        }
        Ok(self.odb.unique_digits(oid, digits)?)
    }

    fn auto_digits(&self, oid: &Oid) -> Result<usize> {
        let least = self.odb.default_digits()?;
        Ok(self.odb.unique_digits(oid, least)?)
    }
}


/// The zlib library behind xgit reports only a generic data error, where upstream's C zlib
/// names the failed header check in parentheses.
fn adapt_inflate_notice(notice: Notice) -> Notice {
    match notice {
        Notice::Error(text) if text == b"inflate: data stream error (data error)" => {
            Notice::Error(b"inflate: data stream error (incorrect header check)".to_vec())
        }
        other => other,
    }
}

/// `commit <date> - <subject>` or `tag <date> - <name>`.
fn describe(oid: &Oid, object: &Object) -> Result<Vec<u8>> {
    if object.kind == ObjectKind::Tag {
        return Ok(match Tag::parse(oid, &object.data) {
            Ok(Some(tag)) => message([&format!("tag {} - ", date::show_short(tag.date, 0)) as _, &tag.name as _]),
            Ok(None) | Err(_) => b"[bad tag, could not parse it]".to_vec(),
        });
    }
    Commit::parse(oid, &object.data)?;
    let end = object.data.windows(2).position(|pair| pair == b"\n\n").unwrap_or(object.data.len());
    let (headers, body) = object.data.split_at(end);
    let header = |key: &[u8]| headers.split(|&byte| byte == b'\n').find_map(|line| line.strip_prefix(key));
    if let Some(encoding) = header(b"encoding ").filter(|name| !name.eq_ignore_ascii_case(b"utf-8")) {
        let text = "showing the subject of a commit in the encoding ";
        return Err(Error::Unsupported(message([&text as _, &encoding as _])));
    }
    let date = header(b"author ").and_then(author_date).unwrap_or_default();
    Ok(message([&format!("commit {date} - ") as _, &subject(body) as _]))
}

/// The date after the address in `Name <email> time zone`.
fn author_date(author: &[u8]) -> Option<String> {
    let end = author.iter().rposition(|&byte| byte == b'>')?;
    let text = std::str::from_utf8(&author[end + 1..]).ok()?;
    let mut words = text.split_ascii_whitespace();
    let time = words.next()?.parse().ok()?;
    let zone = words.next()?.parse().ok()?;
    Some(date::show_short(time, zone))
}

/// The first paragraph of a message on one line.
fn subject(body: &[u8]) -> Vec<u8> {
    let lines = body.split(|&byte| byte == b'\n').map(ctype::trim_end);
    let lines: Vec<&[u8]> = lines.skip_while(|line| line.is_empty()).take_while(|line| !line.is_empty()).collect();
    lines.join(&b' ')
}

impl ObjectNames<'_> {
    /// The id shortened at least `min` digits, or by `core.abbrev` when `min` is `None`.
    pub fn abbreviate(&self, oid: &crate::oid::Oid, min: Option<usize>) -> Result<Vec<u8>> {
        let full = oid.kind().hex_len();
        let digits = match min {
            Some(min) => self.odb.unique_digits(oid, min.clamp(4, full)).map_err(Error::from)?,
            None => self.default_digits(oid)?,
        };
        let text = oid.to_string();
        Ok(text.as_bytes()[..digits.min(text.len())].to_vec())
    }
}
