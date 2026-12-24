use std::collections::BTreeSet;
use std::fmt::Write as _;

pub type Cases = BTreeSet<u32>;

pub fn render(cases: &Cases) -> String {
    let mut out = String::new();
    let mut iter = cases.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end += 1;
            iter.next();
        }
        if !out.is_empty() {
            out.push(',');
        }
        let _ = if start == end {
            write!(out, "{start}")
        } else {
            write!(out, "{start}-{end}")
        };
    }
    if out.is_empty() { "-".to_owned() } else { out }
}

pub fn parse(text: &str) -> Result<Cases, String> {
    let mut cases = Cases::new();
    if text == "-" {
        return Ok(cases);
    }
    for part in text.split(',') {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let start: u32 = start.parse().map_err(|_| format!("bad case range {part:?}"))?;
        let end: u32 = end.parse().map_err(|_| format!("bad case range {part:?}"))?;
        if start > end {
            return Err(format!("reversed case range {part:?}"));
        }
        cases.extend(start..=end);
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_runs_singletons_and_empty() {
        for text in ["-", "1", "1-3", "1-3,5,7-9"] {
            assert_eq!(render(&parse(text).unwrap()), text);
        }
        assert!(parse("3-1").is_err());
        assert!(parse("x").is_err());
    }
}
