use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use std::time::Duration;

use crate::layout::{Layout, Profile};
use crate::ranges::{self, Cases};
use crate::runner::{Job, Outcome, Runner, Subject};
use crate::tables::{self, Baseline, Baselines, Debt, Passing};
use crate::{Args, Tables, audit, diagnose, implemented, plan, subject};

/// Every script gets this long relative to the oracle before it counts as hung. The floor
/// covers debug builds of the bitmap scripts (t5310, t5326, t5327), which run for minutes
/// where the oracle runs for seconds and time out at 60 s on Linux.
const TIMEOUT_FACTOR: u64 = 6;
const TIMEOUT_FLOOR_SECS: u64 = 600;
/// Before the oracle has been timed.
const TIMEOUT_UNKNOWN_SECS: u64 = 3600;
/// Acceptance runs at most this much of the oracle's time, spread over all slots. Some
/// commands are called by every script, and running all of them for every lane would cost
/// more machine time than the work itself; the next full run covers the rest.
const SAMPLE_SECS: u64 = 900;
/// A changed score on an unchanged tree is noise, so regressions must reproduce.
const REGRESSION_RETRIES: usize = 2;

pub fn jobs(scripts: &[String], baselines: &Baselines) -> Vec<Job> {
    let seconds = |script: &String| baselines.get(script).map(|b| b.seconds);
    let mut scripts = scripts.to_vec();
    scripts.sort_by_key(|script| std::cmp::Reverse(seconds(script)));
    scripts
        .into_iter()
        .map(|script| Job {
            timeout: Duration::from_secs(match seconds(&script) {
                Some(seconds) => (seconds * TIMEOUT_FACTOR).max(TIMEOUT_FLOOR_SECS),
                None => TIMEOUT_UNKNOWN_SECS,
            }),
            script,
        })
        .collect()
}

/// Passes that count: the oracle passes them too and both suites have the same shape.
pub fn credited(outcome: &Outcome, baseline: &Baseline) -> Cases {
    if outcome.report.plan.is_some_and(|plan| plan != baseline.plan) {
        return Cases::new();
    }
    outcome.report.passed.intersection(&baseline.required).copied().collect()
}

pub fn run(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    grade(layout, tables, args).map(|(verdict, _)| verdict)
}

/// Runs the pure sweep for each profile on this platform and then prints the nine-cell
/// matrix. One entrypoint for the authoritative correctness ratchet.
pub fn pure_matrix(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let mut status = ExitCode::SUCCESS;
    for profile in Profile::ALL {
        let one = Args {
            profile,
            subject: None,
            pure: true,
            unconfined: false,
            commands: Vec::new(),
            lane: None,
            allow_debt: false,
            accept: true,
            jobs: args.jobs,
            limit: args.limit,
            selectors: Vec::new(),
        };
        // Each profile is graded against its own committed baseline, not the default's.
        if run(layout, &Tables::load(layout, profile)?, &one)? != ExitCode::SUCCESS {
            status = ExitCode::FAILURE;
        }
    }
    if plan::matrix(layout, tables)? != ExitCode::SUCCESS {
        status = ExitCode::FAILURE;
    }
    Ok(status)
}

/// The scripts that judge a unit: all that specify it, then as many callers of what it
/// affects as fit the budget. Scripts that specify an affected command come first, then those
/// that check the most cases per second.
fn sample(tables: &Tables, specified_by: &[String], affected: &BTreeSet<String>) -> (Vec<String>, usize) {
    let specify: BTreeSet<&String> = affected.iter().flat_map(|name| plan::home_scripts(tables, name)).collect();
    let mut callers: Vec<(&String, &Baseline)> = tables
        .baselines
        .iter()
        .filter(|(script, b)| {
            !specified_by.contains(script)
                && !b.required.is_empty()
                && !b.invokes.is_disjoint(affected)
                && tables.suites.get(*script).is_some_and(|s| s.disposition != tables::Disposition::Excluded)
        })
        .collect();
    let total = specified_by.len() + callers.len();
    callers.sort_by_key(|(script, b)| {
        let density = b.required.len() as u64 * 1000 / (b.seconds + 1);
        (!specify.contains(script), std::cmp::Reverse(density))
    });
    let mut chosen = specified_by.to_vec();
    let mut left = SAMPLE_SECS;
    for (script, baseline) in callers {
        let cost = baseline.seconds + 1;
        if cost <= left {
            left -= cost;
            chosen.push(script.clone());
        }
    }
    (chosen, total)
}

/// The acceptance check for one unit, or for several that land together: the audit, no
/// regression in a sample of what the change can affect, and no failing case in the scripts
/// that specify a unit. Failures of a new command in other scripts become debt, which is
/// later work and not this unit's.
pub fn unit(layout: &Layout, tables: &Tables, args: &mut Args) -> Result<ExitCode, String> {
    if args.selectors.is_empty() {
        return Err("unit needs a UNIT: a command or a full script name".into());
    }
    let problems = audit::problems(layout, tables, &args.selectors)?;
    let mut specified_by: Vec<String> = Vec::new();
    let mut affected: BTreeSet<String> = audit::affected_commands(layout, tables)?.into_iter().collect();
    for unit in &args.selectors {
        if tables.commands.contains_key(unit) {
            if !implemented(layout, args.profile)?.contains(unit) {
                return Err(format!("{unit} is not in the command table of crates/xgit-cli/src/commands/mod.rs"));
            }
            specified_by.extend(plan::home_scripts(tables, unit).into_iter().cloned());
            affected.insert(unit.clone());
        } else {
            specified_by.push(unit.clone());
        }
    }
    specified_by.sort_unstable();
    specified_by.dedup();
    for problem in &problems {
        println!("AUDIT {problem}");
    }
    let (chosen, total) = sample(tables, &specified_by, &affected);
    println!("running {} of the {total} scripts this can affect; the next full run covers the rest", chosen.len());
    args.selectors = chosen;
    args.commands.clear();
    let waived = args.allow_debt;
    args.allow_debt = true;
    args.accept &= problems.is_empty();
    let (verdict, credits) = grade(layout, tables, args)?;
    let landed = tables::load_debt(&layout.debt(args.profile))?.implemented;
    let mut incomplete = false;
    for script in &specified_by {
        let required = &tables.baselines[script].required;
        let missing: Cases = match credits.get(script) {
            Some(passed) => required.difference(passed).copied().collect(),
            None => required.clone(),
        };
        let waiting = tables::waiting_cases(&tables.waiting, &landed, script);
        let (excused, missing): (Cases, Cases) = missing.into_iter().partition(|case| waiting.contains(case));
        if !excused.is_empty() {
            println!("WAITING {script} {}", ranges::render(&excused));
        }
        if !missing.is_empty() {
            println!("INCOMPLETE {script} {}", ranges::render(&missing));
            incomplete = true;
        }
    }
    let accepted = verdict == ExitCode::SUCCESS && problems.is_empty() && (waived || !incomplete);
    println!("ACCEPTANCE: {}", if accepted { "met" } else { "not met" });
    Ok(if accepted { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn grade(layout: &Layout, tables: &Tables, args: &Args) -> Result<(ExitCode, Passing), String> {
    let (subject, name) = subject(layout, args)?;
    let commands: BTreeSet<String> = match &subject {
        Subject::Routed { commands, .. } => commands.iter().cloned().collect(),
        Subject::Oracle | Subject::Pure(_) => BTreeSet::new(),
    };
    let narrowed = !args.selectors.is_empty() || !args.commands.is_empty() || args.lane.is_some();
    let scripts: Vec<String> = tables
        .select(args)?
        .into_iter()
        .filter(|script| {
            tables.baselines.get(script).is_some_and(|b| {
                narrowed || name != "hybrid" || !b.invokes.is_disjoint(&commands)
            })
        })
        .collect();
    let logs = layout.results(name, args.profile);
    let runner = Runner { layout, profile: args.profile, subject, options: Vec::new(), logs };
    let report = |outcome: &Outcome| {
        let baseline = &tables.baselines[&outcome.script];
        let passed = credited(outcome, baseline);
        let missing: Cases = baseline.required.difference(&passed).copied().collect();
        if !missing.is_empty() {
            println!(
                "{:<46} {:>4}/{:<4} {}missing {}",
                outcome.script,
                passed.len(),
                baseline.required.len(),
                diagnosis(outcome, baseline),
                ranges::render(&missing)
            );
        }
    };
    let run_all = |scripts: &[String], report: &(dyn Fn(&Outcome) + Sync)| -> Result<Passing, String> {
        let outcomes = runner.run(&jobs(scripts, &tables.baselines), args.jobs, report)?;
        Ok(outcomes
            .into_iter()
            .map(|outcome| {
                let passed = credited(&outcome, &tables.baselines[&outcome.script]);
                (outcome.script, passed)
            })
            .collect())
    };
    let mut credits = run_all(&scripts, &report)?;
    let done: usize = credits.values().map(Cases::len).sum();
    let total: usize = scripts.iter().map(|s| tables.baselines[s].required.len()).sum();
    println!("{name} {}: {done}/{total} required cases in {} scripts", args.profile.name(), scripts.len());
    for script in &scripts {
        let excused = &tables.baselines[script].excused;
        if !excused.is_empty() {
            println!("not counted, waived or about an excluded command: {script} {}", ranges::render(excused));
        }
    }

    let mut retry = |expected: &dyn Fn(&Passing) -> BTreeMap<String, Cases>| -> Result<_, String> {
        for _ in 0..REGRESSION_RETRIES {
            let suspects: Vec<String> = expected(&credits).into_keys().collect();
            if suspects.is_empty() {
                break;
            }
            for (script, passed) in run_all(&suspects, &|_| {})? {
                credits.entry(script).or_default().extend(passed);
            }
        }
        Ok(expected(&credits))
    };
    let verdict = match name {
        "hybrid" => {
            let path = layout.debt(args.profile);
            let mut debt = tables::load_debt(&path)?;
            let introduced: BTreeSet<String> = commands.difference(&debt.implemented).cloned().collect();
            let removed: Vec<&str> = debt.implemented.difference(&commands).map(String::as_str).collect();
            if !removed.is_empty() {
                return Err(format!("commands that had landed are gone: {}", removed.join(" ")));
            }
            let unseen: BTreeSet<String> = introduced.union(&debt.unswept).cloned().collect();
            let failing = retry(&|credits| new_debt(&debt, &tables.baselines, credits))?;
            let mut verdict = ExitCode::SUCCESS;
            for (script, cases) in &failing {
                let excused = !tables.baselines[script].invokes.is_disjoint(&unseen);
                let label = if excused { "NEW DEBT" } else { "REGRESSION" };
                println!("{label} {script} {}", ranges::render(cases));
                if !(excused && args.allow_debt) {
                    verdict = ExitCode::FAILURE;
                }
            }
            if args.accept && verdict == ExitCode::SUCCESS {
                let ungraded = tables.baselines.iter().any(|(script, b)| {
                    !credits.contains_key(script)
                        && !b.invokes.is_disjoint(&unseen)
                        && tables.suites.get(script).is_some_and(|s| s.disposition != tables::Disposition::Excluded)
                });
                debt.unswept = if ungraded { unseen } else { BTreeSet::new() };
                for (script, passed) in &credits {
                    let required = &tables.baselines[script].required;
                    debt.cases.insert(script.clone(), required.difference(passed).copied().collect());
                }
                debt.implemented = commands;
                tables::save_debt(&path, &debt)?;
            }
            verdict
        }
        "pure" => {
            let path = layout.passing(args.profile);
            let mut passing = tables::load_passing(&path)?;
            let lost = retry(&|credits| regressions(&passing, &tables.baselines, credits))?;
            for (script, cases) in &lost {
                println!("REGRESSION {script} {}", ranges::render(cases));
            }
            if !lost.is_empty() {
                return Ok((ExitCode::FAILURE, credits));
            }
            if args.accept {
                for (script, cases) in &credits {
                    let landed = passing.entry(script.clone()).or_default();
                    landed.extend(cases);
                    landed.retain(|case| tables.baselines[script].required.contains(case));
                }
                tables::save_passing(&path, &passing)?;
            }
            ExitCode::SUCCESS
        }
        "other" if args.accept => {
            tables::save_passing(&layout.donor(), &credits)?;
            ExitCode::SUCCESS
        }
        _ => ExitCode::SUCCESS,
    };
    Ok((verdict, credits))
}

fn diagnosis(outcome: &Outcome, baseline: &Baseline) -> String {
    if outcome.timed_out {
        return "TIMEOUT ".to_owned();
    }
    match outcome.report.plan {
        None => "DIED ".to_owned(),
        Some(plan) if plan != baseline.plan => format!("SHAPE(plan {plan}, oracle {}) ", baseline.plan),
        Some(_) => String::new(),
    }
}

/// Required cases that fail now and were not known to fail.
fn new_debt(debt: &Debt, baselines: &Baselines, credits: &Passing) -> BTreeMap<String, Cases> {
    let none = Cases::new();
    credits
        .iter()
        .filter_map(|(script, passed)| {
            let known = debt.cases.get(script).unwrap_or(&none);
            let required = &baselines.get(script)?.required;
            let new: Cases =
                required.iter().filter(|c| !passed.contains(c) && !known.contains(c)).copied().collect();
            (!new.is_empty()).then(|| (script.clone(), new))
        })
        .collect()
}

fn regressions(passing: &Passing, baselines: &Baselines, credits: &Passing) -> BTreeMap<String, Cases> {
    credits
        .iter()
        .filter_map(|(script, now)| {
            let mut lost: Cases = passing.get(script)?.difference(now).copied().collect();
            lost.retain(|case| baselines.get(script).is_some_and(|b| b.required.contains(case)));
            (!lost.is_empty()).then(|| (script.clone(), lost))
        })
        .collect()
}

/// The first pass runs the oracle natively; the second runs it through the router, which
/// proves the router transparent and records which commands each script invokes.
pub fn baseline(layout: &Layout, mut tables: Tables, args: &Args) -> Result<ExitCode, String> {
    let scripts = tables.select(args)?;
    let schedule = jobs(&scripts, &tables.baselines);
    let runner = |subject, name| Runner {
        layout,
        profile: args.profile,
        subject,
        options: Vec::new(),
        logs: layout.results(name, args.profile),
    };
    let native = runner(Subject::Oracle, "oracle").run(&schedule, args.jobs, |_| {})?;
    let routed = Subject::Routed { xgit: Default::default(), commands: Vec::new() };
    let routed = runner(routed, "routed").run(&schedule, args.jobs, |_| {})?;
    let traces = layout.results("routed", args.profile);
    for (first, second) in native.into_iter().zip(routed) {
        let (a, b) = (&first.report, &second.report);
        let (Some(plan), Some(again)) = (a.plan, b.plan) else {
            println!("{}: the oracle did not finish; no case admitted", first.script);
            continue;
        };
        let unstable: Cases = a.passed.symmetric_difference(&b.passed).copied().collect();
        if plan != again || !unstable.is_empty() {
            println!("{}: plans {plan} and {again}, unstable {}", first.script, ranges::render(&unstable));
        }
        if !a.failed.is_empty() {
            println!("{}: oracle fails {}", first.script, ranges::render(&a.failed));
        }
        let trace = std::fs::read(traces.join(format!("{}.trace", first.script))).unwrap_or_default();
        let trace: Vec<(String, usize)> = String::from_utf8_lossy(&trace)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(command, _)| tables.commands.contains_key(*command))
            .filter_map(|(command, place)| Some((command.to_owned(), place.parse().ok()?)))
            .collect();
        let log = std::fs::read(traces.join(format!("{}.log", first.script))).unwrap_or_default();
        let excluded = |command: &str| tables.commands[command].disposition == tables::Disposition::Excluded;
        let calls = diagnose::calls(&log, trace.iter().filter(|(command, _)| excluded(command)));
        let invokes = trace.into_iter().map(|(command, _)| command).collect();
        tables.baselines.insert(
            first.script,
            Baseline {
                seconds: first.elapsed.max(second.elapsed).as_secs(),
                plan: again,
                required: a.passed.intersection(&b.passed).copied().collect(),
                skipped: a.skipped.clone(),
                invokes,
                calls,
                excused: Cases::new(),
            },
        );
    }
    let path = layout.baseline(args.profile);
    tables::save_baseline(&path, &tables.baselines)?;
    println!("wrote {}", path.display());
    Ok(ExitCode::SUCCESS)
}

pub fn count_done(cases: Option<&Cases>, required: &Cases) -> usize {
    cases.map_or(0, |cases| cases.intersection(required).count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::Report;

    fn outcome(passed: &[u32], plan: Option<u32>) -> Outcome {
        Outcome {
            script: "t0001-init".into(),
            report: Report { passed: passed.iter().copied().collect(), plan, ..Default::default() },
            timed_out: false,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn credit_needs_an_oracle_pass_and_the_oracle_shape() {
        let baseline = Baseline { plan: 3, required: Cases::from([1, 2]), ..Default::default() };
        assert_eq!(credited(&outcome(&[1, 3], Some(3)), &baseline), Cases::from([1]));
        assert_eq!(credited(&outcome(&[1], None), &baseline), Cases::from([1]));
        assert!(credited(&outcome(&[1, 2], Some(2)), &baseline).is_empty());
    }

    #[test]
    fn only_unknown_failures_of_required_cases_are_new_debt() {
        let baseline = Baseline { plan: 4, required: Cases::from([1, 2, 3]), ..Default::default() };
        let baselines = Baselines::from([("a".into(), baseline)]);
        let debt = Debt { cases: BTreeMap::from([("a".into(), Cases::from([2]))]), ..Default::default() };
        let credits = |passed: &[u32]| Passing::from([("a".into(), passed.iter().copied().collect())]);
        assert!(new_debt(&debt, &baselines, &credits(&[1, 3])).is_empty());
        assert_eq!(new_debt(&debt, &baselines, &credits(&[1]))["a"], Cases::from([3]));
    }

    #[test]
    fn a_sample_keeps_the_specification_and_prefers_dense_scripts() {
        let script = |seconds, cases| Baseline {
            seconds,
            required: (1..=cases).collect(),
            invokes: BTreeSet::from(["tag".to_owned()]),
            ..Default::default()
        };
        let tables = Tables {
            suites: ["t7004-tag", "t1-long", "t2-dense", "t3-sparse"]
                .map(|name| {
                    let disposition = tables::Disposition::Required;
                    (name.to_owned(), tables::Suite { lane: 'B', row: String::new(), disposition, owns: Vec::new() })
                })
                .into(),
            commands: BTreeMap::new(),
            modules: BTreeMap::new(),
            excluded_cases: Vec::new(),
            waiting: Vec::new(),
            baselines: Baselines::from([
                ("t7004-tag".into(), script(5000, 9)),
                ("t1-long".into(), script(SAMPLE_SECS, 900)),
                ("t2-dense".into(), script(10, 90)),
                ("t3-sparse".into(), script(SAMPLE_SECS - 20, 1)),
            ]),
        };
        let (chosen, total) = sample(&tables, &["t7004-tag".into()], &BTreeSet::from(["tag".into()]));
        assert_eq!((chosen, total), (vec!["t7004-tag".into(), "t2-dense".into(), "t3-sparse".into()], 4));
    }

    #[test]
    fn losing_a_landed_case_is_a_regression_and_an_unrun_script_is_not() {
        let passing =
            Passing::from([("a".into(), Cases::from([1, 2])), ("b".into(), Cases::from([1]))]);
        let now = Passing::from([("a".to_owned(), Cases::from([2, 3]))]);
        let counts = |required: &[u32]| {
            let baseline = Baseline { required: required.iter().copied().collect(), ..Default::default() };
            Baselines::from([("a".into(), baseline)])
        };
        let lost = regressions(&passing, &counts(&[1, 2, 3]), &now);
        assert_eq!(lost, BTreeMap::from([("a".into(), Cases::from([1]))]));
        assert!(regressions(&passing, &counts(&[2, 3]), &now).is_empty(), "an excused case is no regression");
    }
}
