use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;

use crate::layout::{Layout, require};
use crate::ranges::{self, Cases};
use crate::runner::Runner;
use crate::{Args, Tables, grade, subject, tap};

pub fn show(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let [script, case] = &args.selectors[..] else {
        return Err("show needs SCRIPT CASE".into());
    };
    let case: u32 = case.parse().map_err(|_| format!("bad case number {case:?}"))?;
    let mut matches = tables.suites.keys().filter(|name| name.starts_with(script.as_str()));
    let (Some(script), None) = (matches.next(), matches.next()) else {
        return Err(format!("{script:?} must name exactly one script"));
    };
    let (subject, name) = subject(layout, args)?;
    let logs = layout.results(&format!("show-{name}"), args.profile);
    let options = vec!["-x".to_owned(), format!("--run=1-{case}")];
    let runner = Runner { layout, profile: args.profile, subject, options, logs: logs.clone() };
    let outcomes = runner.run(&grade::jobs(std::slice::from_ref(script), &tables.baselines), 1, |_| {})?;
    let log = logs.join(format!("{script}.log"));
    let bytes = std::fs::read(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let failed = outcomes.iter().flat_map(|outcome| &outcome.report.failed);
    let earlier: Cases = failed.copied().filter(|&n| n < case).collect();
    if !earlier.is_empty() {
        println!("earlier failures: {} (fix the first one first)", ranges::render(&earlier));
    }
    match segments(&text).remove(&case) {
        Some(segment) => println!("{segment}"),
        None if outcomes.iter().any(|outcome| outcome.report.skipped.contains(&case)) => println!(
            "case {case} was skipped: the subject lacks a prerequisite the oracle has; see \"ok {case} # skip\" in {}",
            log.with_extension("out").display()
        ),
        None => println!("case {case} never started; full log: {}", log.display()),
    }
    Ok(ExitCode::SUCCESS)
}

/// Splits a verbose log into the text belonging to each case.
fn segments(log: &str) -> BTreeMap<u32, String> {
    let mut segments: BTreeMap<u32, String> = BTreeMap::new();
    let mut current = None;
    for line in log.lines() {
        let heading = line
            .strip_prefix("expecting success of ")
            .or_else(|| line.strip_prefix("checking known breakage of "));
        if let Some(rest) = heading {
            let number = rest.split(' ').next().and_then(|id| id.rsplit('.').next());
            current = number.and_then(|digits| digits.parse().ok());
        }
        if let Some(number) = current {
            let segment = segments.entry(number).or_default();
            segment.push_str(line);
            segment.push('\n');
        }
    }
    segments
}

const MESSAGES: [&str; 6] = ["xgit: ", "conform-router: ", "fatal: ", "error: ", "usage: ", "thread '"];

pub fn blockers(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let (_, name) = subject(layout, args)?;
    let logs = layout.results(name, args.profile);
    require(&logs, "make conform")?;
    let mut ranked: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    for script in tables.select(args)? {
        let Some(baseline) = tables.baselines.get(&script) else { continue };
        let read = |suffix: &str| {
            let bytes = std::fs::read(logs.join(format!("{script}.{suffix}"))).unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let report = tap::parse(&read("out"));
        let segments = segments(&read("log"));
        for case in report.failed.intersection(&baseline.required) {
            let segment = segments.get(case).map_or("", String::as_str);
            let mut messages: BTreeSet<&str> =
                segment.lines().filter(|line| MESSAGES.iter().any(|m| line.starts_with(m))).collect();
            if messages.is_empty() {
                messages.insert("(wrong output or state, no error message)");
            }
            for message in messages {
                let entry = ranked.entry(message.to_owned()).or_default();
                entry.0 += 1;
                entry.1.insert(script.clone());
            }
        }
    }
    let mut ranked: Vec<_> = ranked.into_iter().collect();
    ranked.sort_by_key(|(_, (cases, _))| std::cmp::Reverse(*cases));
    for (message, (cases, scripts)) in ranked.iter().take(args.limit) {
        let sample: Vec<&str> = scripts.iter().take(3).map(String::as_str).collect();
        println!("{cases:>5} cases {:>4} scripts  {message}", scripts.len());
        println!("{:>26}{}", "", sample.join(" "));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbose_logs_split_by_case() {
        let log = "expecting success of 0001.1 'a': \nfatal: x\nnot ok 1 - a\n\
                   expecting success of 0001.2 'b': \nok 2 - b\n";
        assert!(segments(log)[&1].contains("fatal: x"));
        assert!(!segments(log)[&2].contains("fatal: x"));
    }
}
