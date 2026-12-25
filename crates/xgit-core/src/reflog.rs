//! Reading, walking, appending and expiring reflogs.

pub mod expire;
pub mod show;
pub mod walk;
pub mod write;

use crate::oid::{HashKind, Oid};

/// One change of a ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflogEntry {
    pub old: Oid,
    pub new: Oid,
    /// `Name <email>`.
    pub committer: Vec<u8>,
    /// Seconds since the epoch.
    pub time: i64,
    /// The time zone as its four digits read, so +0130 is 130.
    pub zone: i32,
    pub message: Vec<u8>,
}

impl ReflogEntry {
    /// Adds the line that [`Reflog::parse`] reads.
    pub(crate) fn write_to(&self, text: &mut Vec<u8>) {
        let Self { old, new, committer, time, zone, message } = self;
        text.extend_from_slice(format!("{old} {new} ").as_bytes());
        text.extend_from_slice(committer);
        text.extend_from_slice(format!(" {time} {zone:+05}\t").as_bytes());
        text.extend_from_slice(message);
        text.push(b'\n');
    }
}

/// The history of one ref, oldest change first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reflog {
    pub entries: Vec<ReflogEntry>,
    /// The numbers, from 1, of lines that are not entries. Upstream skips them.
    pub malformed: Vec<usize>,
}

impl Reflog {
    pub fn parse(text: &[u8], hash: HashKind) -> Self {
        let mut log = Self::default();
        for (at, line) in text.split_inclusive(|&byte| byte == b'\n').enumerate() {
            match parse_line(line, hash) {
                Some(entry) => log.entries.push(entry),
                None => log.malformed.push(at + 1),
            }
        }
        log
    }
}

/// `old SP new SP name <email> SP time SP zone TAB message LF`.
fn parse_line(line: &[u8], hash: HashKind) -> Option<ReflogEntry> {
    let line = line.strip_suffix(b"\n")?;
    let (old, rest) = id(line, hash)?;
    let (new, rest) = id(rest, hash)?;
    let end = rest.iter().position(|&byte| byte == b'>')? + 1;
    let (committer, rest) = rest.split_at(end);
    let rest = rest.strip_prefix(b" ")?;
    let digits = rest.iter().position(|byte| !byte.is_ascii_digit())?;
    let time = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok().filter(|time| *time != 0)?;
    let rest = rest[digits..].strip_prefix(b" ")?;
    let (sign, rest) = match rest.split_first()? {
        (b'+', rest) => (1, rest),
        (b'-', rest) => (-1, rest),
        _ => return None,
    };
    let (zone, message) = rest.split_first_chunk::<4>()?;
    let mut value = 0;
    for digit in zone {
        value = value * 10 + i32::from(digit.is_ascii_digit().then(|| digit - b'0')?);
    }
    let message = message.strip_prefix(b"\t").unwrap_or(message);
    Some(ReflogEntry { old, new, committer: committer.to_vec(), time, zone: sign * value, message: message.to_vec() })
}

fn id(text: &[u8], hash: HashKind) -> Option<(Oid, &[u8])> {
    let (hex, rest) = text.split_at_checked(hash.hex_len())?;
    Some((Oid::from_hex(hash, hex)?, rest.strip_prefix(b" ")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_parse_and_bad_lines_are_counted() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let (a, b) = ("0".repeat(hash.hex_len()), "ab".repeat(hash.raw_len()));
            let text = format!(
                "{a} {b} A U <a@u> 1112911993 -0730\tcommit: one\n\
                 {b} {a} A <a> 0 +0000\tno time\n\
                 junk\n\
                 {b} {b} A <a> 5 +0000\n\
                 {b} {b} A <a> 6 +0000\tcut"
            );
            let log = Reflog::parse(text.as_bytes(), hash);
            assert_eq!(log.malformed, [2, 3, 5]);
            let first = &log.entries[0];
            assert!(first.old.is_null());
            assert_eq!(first.new.to_string(), b);
            assert_eq!((first.time, first.zone), (1_112_911_993, -730));
            assert_eq!((&first.committer[..], &first.message[..]), (&b"A U <a@u>"[..], &b"commit: one"[..]));
            assert_eq!(log.entries[1].message, b"");
            let mut written = Vec::new();
            first.write_to(&mut written);
            assert_eq!(written, text.split_inclusive('\n').next().unwrap().as_bytes());
        }
    }
}
