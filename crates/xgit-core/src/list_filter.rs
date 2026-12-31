//! Parsing `--filter` specifications.
//!
//! Ported from upstream `list-objects-filter-options.c`. Applying a parsed filter to a walk
//! belongs to [`crate::list_objects`]; this module is the single place that reads the text.

use crate::object::ObjectKind;
use crate::{Error, Result};

pub use crate::list_objects::FilterOptions;

const RESERVED_NON_WS: &[u8] = b"~`!@#$^&*()[]{}\\;'\",<>?";

pub fn url_encode(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &byte in raw {
        let allowed = byte > b' ' && byte != b'%' && byte != b'+' && !RESERVED_NON_WS.contains(&byte);
        if allowed {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
    out
}

pub fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut at = 0usize;
    while at < input.len() {
        if input[at] == b'%'
            && at + 2 < input.len()
            && let Some(high) = (input[at + 1] as char).to_digit(16)
            && let Some(low) = (input[at + 2] as char).to_digit(16)
        {
            out.push((high * 16 + low) as u8);
            at += 3;
            continue;
        }
        out.push(input[at]);
        at += 1;
    }
    out
}

fn parse_ulong(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value: u64 = 0;
    let mut position = 0usize;
    while position < bytes.len() && bytes[position].is_ascii_digit() {
        value = value.checked_mul(10)?.checked_add(u64::from(bytes[position] - b'0'))?;
        position += 1;
    }
    if position == 0 {
        return None;
    }
    if position < bytes.len() {
        let multiplier = match bytes[position].to_ascii_lowercase() {
            b'k' => 1024u64,
            b'm' => 1024 * 1024,
            b'g' => 1024 * 1024 * 1024,
            _ => return None,
        };
        position += 1;
        if position != bytes.len() {
            return None;
        }
        value = value.checked_mul(multiplier)?;
    }
    Some(value)
}

fn has_reserved(spec: &[u8]) -> Option<u8> {
    spec.iter().copied().find(|byte| *byte <= b' ' || RESERVED_NON_WS.contains(byte))
}

/// Parses one filter specification gently, as upstream `gently_parse_list_objects_filter`.
pub fn parse_one(raw: &[u8]) -> std::result::Result<FilterOptions, Vec<u8>> {
    parse_gently(raw)
}

fn parse_gently(raw: &[u8]) -> std::result::Result<FilterOptions, Vec<u8>> {
    if raw == b"auto" {
        return Err(b"'auto' filter not supported by this command".to_vec());
    }
    if raw == b"blob:none" {
        return Ok(FilterOptions::BlobNone);
    }
    if let Some(value) = raw.strip_prefix(b"blob:limit=")
        && let Some(limit) = parse_ulong(value)
    {
        return Ok(FilterOptions::BlobLimit(limit));
    }
    if let Some(value) = raw.strip_prefix(b"tree:") {
        return match parse_ulong(value) {
            Some(depth) => Ok(FilterOptions::TreeDepth(depth)),
            None => Err(b"expected 'tree:<depth>'".to_vec()),
        };
    }
    if let Some(value) = raw.strip_prefix(b"sparse:oid=") {
        return Ok(FilterOptions::SparseOid(value.to_vec()));
    }
    if raw.starts_with(b"sparse:path=") {
        return Err(b"sparse:path filters support has been dropped".to_vec());
    }
    if let Some(value) = raw.strip_prefix(b"object:type=") {
        return match ObjectKind::from_name(value) {
            Some(kind) => Ok(FilterOptions::ObjectType(kind)),
            None => Err([
                b"'".as_slice(),
                value,
                b"' for 'object:type=<type>' is not a valid object type",
            ]
            .concat()),
        };
    }
    if let Some(rest) = raw.strip_prefix(b"combine:") {
        if rest.is_empty() {
            return Err(b"expected something after combine:".to_vec());
        }
        let mut subs = Vec::new();
        for part in rest.split(|&byte| byte == b'+') {
            if part.is_empty() {
                continue;
            }
            if let Some(bad) = has_reserved(part) {
                return Err(format!("must escape char in sub-filter-spec: '{}'", bad as char).into_bytes());
            }
            subs.push(parse_gently(&percent_decode(part))?);
        }
        return Ok(FilterOptions::Combine(subs));
    }
    Err([b"invalid filter-spec '".as_slice(), raw, b"'"].concat())
}

pub fn parse_filter(existing: &mut Option<FilterOptions>, raw: &[u8]) -> Result<()> {
    let parsed = parse_gently(raw).map_err(Error::Fatal)?;
    *existing = Some(match existing.take() {
        None => parsed,
        Some(FilterOptions::Combine(mut parts)) => match parsed {
            FilterOptions::Combine(more) => {
                parts.extend(more);
                FilterOptions::Combine(parts)
            }
            other => {
                parts.push(other);
                FilterOptions::Combine(parts)
            }
        },
        Some(old) => match parsed {
            FilterOptions::Combine(mut more) => {
                let mut parts = vec![old];
                parts.append(&mut more);
                FilterOptions::Combine(parts)
            }
            other => FilterOptions::Combine(vec![old, other]),
        },
    });
    Ok(())
}

/// The textual form of a parsed filter, as `--filter=<spec>` carries it. Upstream
/// `expand_list_objects_filter_spec`.
pub fn expand_filter(filter: &FilterOptions) -> Vec<u8> {
    match filter {
        FilterOptions::BlobNone => b"blob:none".to_vec(),
        FilterOptions::BlobLimit(limit) => format!("blob:limit={limit}").into_bytes(),
        FilterOptions::TreeDepth(depth) => format!("tree:{depth}").into_bytes(),
        FilterOptions::SparseOid(oid) => [b"sparse:oid=".as_slice(), oid].concat(),
        FilterOptions::ObjectType(kind) => [b"object:type=".as_slice(), kind.name().as_bytes()].concat(),
        FilterOptions::Combine(parts) => {
            let mut spec = b"combine:".to_vec();
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    spec.push(b'+');
                }
                spec.extend_from_slice(&url_encode(&expand_filter(part)));
            }
            spec
        }
    }
}

/// The configuration key naming a filter choice, for `uploadpackfilter.<name>.allow`.
pub fn config_name(filter: &FilterOptions) -> &'static str {
    match filter {
        FilterOptions::BlobNone => "blob:none",
        FilterOptions::BlobLimit(_) => "blob:limit",
        FilterOptions::TreeDepth(_) => "tree",
        FilterOptions::SparseOid(_) => "sparse:oid",
        FilterOptions::ObjectType(_) => "object:type",
        FilterOptions::Combine(_) => "combine",
    }
}

/// Whether `--path-walk` can apply this filter. Upstream `path_walk_filter_compatible`.
pub fn path_walk_compatible(filter: &Option<FilterOptions>) -> bool {
    fn compatible(filter: &FilterOptions) -> bool {
        match filter {
            FilterOptions::BlobNone | FilterOptions::BlobLimit(_) | FilterOptions::ObjectType(_) => true,
            FilterOptions::TreeDepth(depth) => *depth == 0,
            FilterOptions::SparseOid(_) => true,
            FilterOptions::Combine(parts) => parts.iter().all(compatible),
        }
    }
    filter.as_ref().is_none_or(compatible)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &[u8]) -> Result<Option<FilterOptions>> {
        let mut filter = None;
        parse_filter(&mut filter, raw)?;
        Ok(filter)
    }

    #[test]
    fn specs_parse_and_combine() {
        assert_eq!(parsed(b"blob:none").unwrap(), Some(FilterOptions::BlobNone));
        assert_eq!(parsed(b"blob:limit=1k").unwrap(), Some(FilterOptions::BlobLimit(1024)));
        assert_eq!(parsed(b"tree:0").unwrap(), Some(FilterOptions::TreeDepth(0)));
        assert_eq!(
            parsed(b"sparse:oid=main:pattern").unwrap(),
            Some(FilterOptions::SparseOid(b"main:pattern".to_vec()))
        );
        assert_eq!(
            parsed(b"object:type=blob").unwrap(),
            Some(FilterOptions::ObjectType(ObjectKind::Blob))
        );
        let mut filter = None;
        parse_filter(&mut filter, b"blob:limit=1001").unwrap();
        parse_filter(&mut filter, b"blob:limit=10001").unwrap();
        assert_eq!(
            filter,
            Some(FilterOptions::Combine(vec![FilterOptions::BlobLimit(1001), FilterOptions::BlobLimit(10001)]))
        );
        let mut filter = None;
        parse_filter(&mut filter, b"combine:blob:none+sparse:oid=HEAD%3Aa").unwrap();
        assert_eq!(
            filter,
            Some(FilterOptions::Combine(vec![
                FilterOptions::BlobNone,
                FilterOptions::SparseOid(b"HEAD:a".to_vec())
            ]))
        );
    }

    #[test]
    fn bad_specs_report_upstream_wording() {
        assert_eq!(
            parsed(b"nonsense").unwrap_err(),
            Error::Fatal(b"invalid filter-spec 'nonsense'".to_vec())
        );
        assert_eq!(
            parsed(b"sparse:path=x").unwrap_err(),
            Error::Fatal(b"sparse:path filters support has been dropped".to_vec())
        );
        assert_eq!(
            parsed(b"tree:x").unwrap_err(),
            Error::Fatal(b"expected 'tree:<depth>'".to_vec())
        );
        assert_eq!(
            parsed(b"auto").unwrap_err(),
            Error::Fatal(b"'auto' filter not supported by this command".to_vec())
        );
        assert_eq!(
            parsed(b"object:type=nope").unwrap_err(),
            Error::Fatal(b"'nope' for 'object:type=<type>' is not a valid object type".to_vec())
        );
    }
}
