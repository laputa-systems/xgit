use crate::ctype;
use crate::date::{self, DateMode, DateModeType};
use crate::error::message;
use crate::oid::Oid;
use crate::reflog::ReflogEntry;
use crate::{Error, Result};

pub(super) struct ReadAt {
    pub found: bool,
    pub oid: Oid,
    pub timestamp: i64,
    pub tz: i32,
    pub message: Vec<u8>,
    pub cutoff_cnt: i32,
}

pub(super) fn read_ref_at(
    entries: &[ReflogEntry],
    at_time: i64,
    mut cnt: i32,
    current: Oid,
    refname: &[u8],
) -> Result<ReadAt> {
    let mut oid = current;
    let mut ooid = Oid::null(current.kind());
    let mut reccnt = 0_i32;
    for entry in entries.iter().rev() {
        if entry.time <= at_time || cnt == 0 {
            let cutoff_cnt = reccnt;
            if !ooid.is_null() || entry.time == at_time {
                oid = entry.new;
            }
            return Ok(ReadAt {
                found: true,
                oid,
                timestamp: entry.time,
                tz: entry.zone,
                message: entry.message.clone(),
                cutoff_cnt,
            });
        }
        reccnt += 1;
        ooid = entry.old;
        if cnt > 0 {
            cnt -= 1;
        }
    }
    if reccnt == 0 {
        if cnt == 0 {
            return Ok(ReadAt {
                found: false,
                oid: current,
                timestamp: 0,
                tz: 0,
                message: b"empty reflog".to_vec(),
                cutoff_cnt: 0,
            });
        }
        return Err(Error::Fatal(message([&"log for " as _, &refname as _, &" is empty" as _])));
    }
    if let Some(oldest) = entries.first() {
        let mut oid = oldest.old;
        if at_time != 0 && oid.is_null() {
            oid = oldest.new;
        }
        return Ok(ReadAt {
            found: false,
            oid,
            timestamp: oldest.time,
            tz: oldest.zone,
            message: oldest.message.clone(),
            cutoff_cnt: reccnt,
        });
    }
    Ok(ReadAt { found: false, oid: current, timestamp: 0, tz: 0, message: Vec::new(), cutoff_cnt: reccnt })
}

pub(super) fn format_message(
    timestamp: i64,
    tz: i32,
    message: &[u8],
    now: i64,
) -> Result<Vec<u8>> {
    let mode = DateMode::from_type(DateModeType::Relative);
    let relative = date::show_date(timestamp, tz, &mode, now)?;
    let line = match message.iter().position(|&byte| byte == b'\n') {
        Some(at) => &message[..at],
        None => message,
    };
    let mut out = Vec::new();
    out.push(b'(');
    out.extend_from_slice(&relative);
    out.extend_from_slice(b") ");
    if line.is_empty() {
        out.extend_from_slice(b"(none)");
    } else {
        out.extend_from_slice(line);
    }
    Ok(out)
}

pub(super) fn parse_unsigned_prefix(text: &[u8]) -> (i32, usize) {
    let mut at = 0;
    while at < text.len() && ctype::is_space(text[at]) {
        at += 1;
    }
    let mut negative = false;
    if at < text.len() && matches!(text[at], b'+' | b'-') {
        negative = text[at] == b'-';
        at += 1;
    }
    let start = at;
    let mut value = 0_u64;
    let mut overflow = false;
    while at < text.len() && text[at].is_ascii_digit() {
        let digit = u64::from(text[at] - b'0');
        match value.checked_mul(10).and_then(|current| current.checked_add(digit)) {
            Some(current) => value = current,
            None => {
                overflow = true;
                value = u64::MAX;
            }
        }
        at += 1;
    }
    if at == start {
        return (0, 0);
    }
    let value = if overflow {
        u64::MAX
    } else if negative {
        value.wrapping_neg()
    } else {
        value
    };
    let truncated = (value & 0xffff_ffff) as u32;
    (truncated as i32, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_prefix_matches_strtoul_truncation() {
        assert_eq!(parse_unsigned_prefix(b"4,base"), (4, 1));
        assert_eq!(parse_unsigned_prefix(b" 12"), (12, 3));
        assert_eq!(parse_unsigned_prefix(b"abc"), (0, 0));
        assert_eq!(parse_unsigned_prefix(b""), (0, 0));
        assert_eq!(parse_unsigned_prefix(b"-1"), (-1, 2));
    }
}
