//! Pseudo-merge groups: configuration, reference matching and selection.
//!
//! Ported from upstream Git `pseudo-merge.c` and `pseudo-merge.h`.

use std::collections::{HashMap, HashSet};

use crate::config::{Config, Entry};
use crate::date;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::regex::{Flags, LineStart, Regex, Syntax};
use crate::{Error, Result};

const DEFAULT_DECAY: f64 = 1.0;
const DEFAULT_MAX_MERGES: i32 = 64;
const DEFAULT_SAMPLE_RATE: f64 = 1.0;
const DEFAULT_STABLE_SIZE: i32 = 512;
const MIN_PSEUDO_MERGE_SIZE: u32 = 8;
const MAX_CAPTURE_GROUPS: usize = 16;

/// One `bitmapPseudoMerge.<name>` group.
pub struct PseudoMergeGroup {
    pub pattern: Regex,
    pub decay: f64,
    pub max_merges: i32,
    pub sample_rate: f64,
    pub stable_size: i32,
    pub threshold: u64,
    pub stable_threshold: u64,
}

/// A reference that points to a commit in the pack being indexed.
pub struct RefCommit {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub date: i64,
}

/// Selected pseudo-merges and the map from each commit to the merges containing it.
pub struct PseudoMergeSelection {
    pub merges: Vec<Vec<Oid>>,
    pub membership: HashMap<Oid, Vec<u32>>,
}

struct GroupBuilder {
    name: Vec<u8>,
    pattern: Option<Regex>,
    decay: f64,
    max_merges: i32,
    sample_rate: f64,
    stable_size: i32,
    threshold: u64,
    stable_threshold: u64,
}

impl GroupBuilder {
    fn new(name: Vec<u8>, now: i64) -> Self {
        Self {
            name,
            pattern: None,
            decay: DEFAULT_DECAY,
            max_merges: DEFAULT_MAX_MERGES,
            sample_rate: DEFAULT_SAMPLE_RATE,
            stable_size: DEFAULT_STABLE_SIZE,
            threshold: approxidate_u64(b"1.week.ago", now),
            stable_threshold: approxidate_u64(b"1.month.ago", now),
        }
    }
}

fn approxidate_u64(text: &[u8], now: i64) -> u64 {
    let timestamp = date::approxidate(text, now);
    u64::try_from(timestamp).unwrap_or(0)
}

fn missing_value(key: &[u8]) -> Vec<u8> {
    message([&"missing value for '" as _, &key as _, &"'" as _])
}

fn bad_number(key: &[u8], value: &[u8]) -> Error {
    Error::fatal(message([
        &"bad numeric config value '" as _,
        &value as _,
        &"' for '" as _,
        &key as _,
        &"'" as _,
    ]))
}

fn parse_double(entry: &Entry) -> Result<f64> {
    let value = entry
        .value
        .as_deref()
        .ok_or_else(|| Error::Fatal(missing_value(&entry.key)))?;
    let invalid = || bad_number(&entry.key, value);
    let text = std::str::from_utf8(value).map_err(|_| invalid())?;
    let (number, factor) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (&text[..text.len() - 1], 1024.0),
        Some(b'm' | b'M') => (&text[..text.len() - 1], 1024.0 * 1024.0),
        Some(b'g' | b'G') => (&text[..text.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (text, 1.0),
    };
    if number.is_empty() {
        return Err(invalid());
    }
    let parsed: f64 = number.parse().map_err(|_| invalid())?;
    if parsed.is_infinite() {
        return Err(invalid());
    }
    Ok(parsed * factor)
}

/// Loads every `bitmapPseudoMerge.<name>` group, in configuration order.
///
/// # Errors
///
/// Returns an error for a missing pattern, an invalid pattern, a malformed number or
/// thresholds in the wrong order.
pub fn load_pseudo_merges(
    config: &Config,
    environment: &Environment,
    notices: &Notices,
) -> Result<Vec<PseudoMergeGroup>> {
    let now = date::now(environment);
    let mut builders: Vec<GroupBuilder> = Vec::new();
    let mut stopped = false;
    for entry in config.entries() {
        if stopped {
            break;
        }
        let Some(rest) = entry.key.strip_prefix(b"bitmappseudomerge.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let sub = &rest[..dot];
        let key = &rest[dot + 1..];
        if sub.is_empty() {
            continue;
        }
        let at = match builders.iter().position(|group| group.name == sub) {
            Some(at) => at,
            None => {
                builders.push(GroupBuilder::new(sub.to_vec(), now));
                builders.len() - 1
            }
        };
        let group = &mut builders[at];
        match key {
            b"pattern" => {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::Failed {
                        message: missing_value(&entry.key),
                        status: 128,
                    });
                };
                let mut anchored = Vec::with_capacity(value.len() + 1);
                if value.first() != Some(&b'^') {
                    anchored.push(b'^');
                }
                anchored.extend_from_slice(value);
                let flags = Flags { utf8: crate::regex::uses_utf8(environment), ..Flags::default() };
                let pattern = Regex::compile(&anchored, Syntax::Extended, flags).map_err(|_| {
                    Error::fatal(message([
                        &"failed to load pseudo-merge regex for " as _,
                        &sub as _,
                        &": '" as _,
                        &anchored as _,
                        &"'" as _,
                    ]))
                })?;
                group.pattern = Some(pattern);
            }
            b"decay" => {
                let decay = parse_double(entry)?;
                if decay < 0.0 {
                    notices.warning(message([
                        &entry.key as _,
                        &" must be non-negative, using default" as _,
                    ]));
                } else {
                    group.decay = decay;
                }
            }
            b"samplerate" => {
                let rate = parse_double(entry)?;
                if !(rate > 0.0 && rate <= 1.0) {
                    notices.warning(message([
                        &entry.key as _,
                        &" must be between 0 (exclusive) and 1, using default" as _,
                    ]));
                } else {
                    group.sample_rate = rate;
                }
            }
            b"threshold" | b"stablethreshold" => {
                let Some(value) = entry.value.as_deref() else {
                    notices.error(missing_value(&entry.key));
                    stopped = true;
                    continue;
                };
                let Some(parsed) = date::parse_expiry_date(value, now) else {
                    notices.error(message([
                        &"'" as _,
                        &value as _,
                        &"' for '" as _,
                        &entry.key as _,
                        &"' is not a valid timestamp" as _,
                    ]));
                    stopped = true;
                    continue;
                };
                if key == b"threshold" {
                    group.threshold = parsed;
                } else {
                    group.stable_threshold = parsed;
                }
            }
            b"maxmerges" => {
                let value = entry.small_integer()?;
                if value < 0 {
                    notices.warning(message([
                        &entry.key as _,
                        &" must be non-negative, using default" as _,
                    ]));
                } else {
                    group.max_merges = i32::try_from(value).unwrap_or(i32::MAX);
                }
            }
            b"stablesize" => {
                let value = entry.small_integer()?;
                if value <= 0 {
                    notices.warning(message([
                        &entry.key as _,
                        &" must be positive, using default" as _,
                    ]));
                } else {
                    group.stable_size = i32::try_from(value).unwrap_or(i32::MAX);
                }
            }
            _ => {}
        }
    }
    let mut groups = Vec::with_capacity(builders.len());
    for builder in builders {
        let Some(pattern) = builder.pattern else {
            return Err(Error::fatal(message([
                &"pseudo-merge group '" as _,
                &builder.name as _,
                &"' missing required pattern" as _,
            ])));
        };
        if builder.threshold < builder.stable_threshold {
            return Err(Error::fatal(message([
                &"pseudo-merge group '" as _,
                &builder.name as _,
                &"' has unstable threshold before stable one" as _,
            ])));
        }
        groups.push(PseudoMergeGroup {
            pattern,
            decay: builder.decay,
            max_merges: builder.max_merges,
            sample_rate: builder.sample_rate,
            stable_size: builder.stable_size,
            threshold: builder.threshold,
            stable_threshold: builder.stable_threshold,
        });
    }
    Ok(groups)
}

struct Matches {
    stable: Vec<(Oid, i64)>,
    unstable: Vec<(Oid, i64)>,
}

fn gitexp(mut base: f64, mut exp: i32) -> f64 {
    let mut result = 1.0_f64;
    loop {
        if exp % 2 != 0 {
            result *= base;
        }
        exp >>= 1;
        if exp == 0 {
            break;
        }
        base *= base;
    }
    result
}

fn group_size(group: &PseudoMergeGroup, unstable_nr: u32, index: u32) -> u32 {
    let exponent = group.decay as i32;
    let mut scale = 0.0_f64;
    for n in 0..group.max_merges.max(0) as u32 {
        scale += 1.0 / gitexp(f64::from(n + 1), exponent);
    }
    let scale = f64::from(unstable_nr) / scale;
    ((scale / gitexp(f64::from(index + 1), exponent)) + 0.5) as u32
}

fn record(membership: &mut HashMap<Oid, Vec<u32>>, oid: Oid, merge: u32) {
    membership.entry(oid).or_default().push(merge);
}

fn select_matches(
    group: &PseudoMergeGroup,
    matches: &mut Matches,
    merges: &mut Vec<Vec<Oid>>,
    membership: &mut HashMap<Oid, Vec<u32>>,
) {
    if matches.stable.is_empty() && matches.unstable.is_empty() {
        return;
    }
    matches.stable.sort_by_key(|&(_, date)| date);
    matches.unstable.sort_by_key(|&(_, date)| date);

    let stable_size = group.stable_size.max(1) as usize;
    let stable_nr = matches.stable.len();
    let stable_merges_nr = stable_nr / stable_size + usize::from(stable_nr % stable_size != 0);
    let mut j = 0usize;
    for _ in 0..stable_merges_nr {
        let merge = merges.len() as u32;
        let mut parents = Vec::new();
        loop {
            if j >= stable_nr {
                break;
            }
            let (oid, _) = matches.stable[j];
            j += 1;
            parents.push(oid);
            record(membership, oid, merge);
            if j % stable_size != 0 {
                continue;
            }
            break;
        }
        if !parents.is_empty() {
            merges.push(parents);
        }
    }

    if group.max_merges <= 0 {
        return;
    }
    let unstable_nr = matches.unstable.len();
    let divisor = (1.0_f64 / group.sample_rate) as u32;
    let mut j = 0usize;
    for i in 0..group.max_merges as u32 {
        let size = group_size(group, unstable_nr as u32, i);
        let end = if size < MIN_PSEUDO_MERGE_SIZE {
            unstable_nr
        } else {
            j.saturating_add(size as usize)
        };
        let merge = merges.len() as u32;
        let mut parents = Vec::new();
        while j < end && j < unstable_nr {
            let index = j;
            j += 1;
            if divisor != 0 && index % divisor as usize != 0 {
                continue;
            }
            let (oid, _) = matches.unstable[index];
            parents.push(oid);
            record(membership, oid, merge);
        }
        if !parents.is_empty() {
            merges.push(parents);
        }
        if end >= unstable_nr {
            break;
        }
    }
}

/// Partitions matching reference tips into pseudo-merges.
pub fn select_pseudo_merges(
    groups: &[PseudoMergeGroup],
    refs: &[RefCommit],
    bitmapped: &HashSet<Oid>,
) -> PseudoMergeSelection {
    let mut merges: Vec<Vec<Oid>> = Vec::new();
    let mut membership: HashMap<Oid, Vec<u32>> = HashMap::new();
    for group in groups {
        let mut buckets: Vec<(Vec<u8>, Matches)> = Vec::new();
        for reference in refs {
            let captures = match group.pattern.find_captures(&reference.name, LineStart::Yes) {
                Ok(Some(captures)) => captures,
                Ok(None) | Err(_) => continue,
            };
            let mut group_name = Vec::new();
            let start = usize::from(captures.len() > 1);
            for (index, capture) in captures.iter().enumerate().skip(start) {
                if index >= MAX_CAPTURE_GROUPS {
                    break;
                }
                let Some(range) = capture else { continue };
                if !group_name.is_empty() {
                    group_name.push(b'-');
                }
                group_name.extend_from_slice(&reference.name[range.clone()]);
            }
            let at = match buckets.iter().position(|(name, _)| *name == group_name) {
                Some(at) => at,
                None => {
                    buckets.push((group_name, Matches { stable: Vec::new(), unstable: Vec::new() }));
                    buckets.len() - 1
                }
            };
            let matches = &mut buckets[at].1;
            let date = reference.date as u64;
            if date <= group.stable_threshold {
                matches.stable.push((reference.oid, reference.date));
            } else if date <= group.threshold && !bitmapped.contains(&reference.oid) {
                matches.unstable.push((reference.oid, reference.date));
            }
        }
        for (_, mut matches) in buckets {
            select_matches(group, &mut matches, &mut merges, &mut membership);
        }
    }
    PseudoMergeSelection { merges, membership }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_size_follows_the_decay_series() {
        let group = PseudoMergeGroup {
            pattern: Regex::compile(b"^refs/", Syntax::Extended, Flags::default()).unwrap(),
            decay: 1.0,
            max_merges: 2,
            sample_rate: 1.0,
            stable_size: 512,
            threshold: u64::MAX,
            stable_threshold: 0,
        };
        assert_eq!(group_size(&group, 128, 0), 85);
        assert_eq!(group_size(&group, 128, 1), 43);
        assert_eq!(group_size(&group, 512, 0), 341);
    }
}
