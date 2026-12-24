use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use crate::ranges::{self, Cases};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Required,
    /// Waiting on fleet evidence. Reported, never counted as done or as out of scope.
    Conditional,
    Excluded,
}

#[derive(Debug)]
pub struct Suite {
    pub lane: char,
    pub row: String,
    pub disposition: Disposition,
    /// For work that no command owns: the modules, and other files by path, that this script's
    /// unit may write beside those of the landed commands it calls.
    pub owns: Vec<String>,
}

pub type Suites = BTreeMap<String, Suite>;

#[derive(Debug)]
pub struct GitCommand {
    pub lane: char,
    pub disposition: Disposition,
    /// Commands whose modules this one builds on; all must be implemented first.
    pub needs: Vec<String>,
    /// `xgit-core` modules this unit may write. Two open units never share one.
    pub modules: Vec<String>,
    pub note: String,
}

pub type GitCommands = BTreeMap<String, GitCommand>;

pub fn load_commands(path: &Path) -> Result<GitCommands, String> {
    let list = |text: &str| -> Vec<String> {
        text.split(',').filter(|item| *item != "-").map(str::to_owned).collect()
    };
    let mut commands = GitCommands::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let [name, lane, disposition, needs, modules, _fleet, note] = fields[..] else {
            return Err(format!("{}:{line}: expected 7 columns", path.display()));
        };
        let at = |e: String| format!("{}:{line}: {e}", path.display());
        let command = GitCommand {
            lane: parse_lane(lane).map_err(at)?,
            disposition: Disposition::parse(disposition).map_err(at)?,
            needs: list(needs),
            modules: list(modules),
            note: note.to_owned(),
        };
        if commands.insert(name.to_owned(), command).is_some() {
            return Err(at(format!("{name} is listed twice")));
        }
    }
    Ok(commands)
}

/// Where a shared concept lives and what it is ported from.
#[derive(Debug)]
pub struct Module {
    /// Paths in the pinned Git source.
    pub upstream: Vec<String>,
    /// Paths in the pinned grit-lib source.
    pub donor: Vec<String>,
    pub holds: String,
}

pub type Modules = BTreeMap<String, Module>;

pub fn load_modules(path: &Path) -> Result<Modules, String> {
    let list = |text: &str| -> Vec<String> {
        text.split(' ').filter(|item| *item != "-").map(str::to_owned).collect()
    };
    let mut modules = Modules::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let [name, upstream, donor, holds] = fields[..] else {
            return Err(format!("{}:{line}: expected 4 columns", path.display()));
        };
        let module = Module { upstream: list(upstream), donor: list(donor), holds: holds.to_owned() };
        if modules.insert(name.to_owned(), module).is_some() {
            return Err(format!("{}:{line}: {name} is listed twice", path.display()));
        }
    }
    Ok(modules)
}

pub fn parse_lane(text: &str) -> Result<char, String> {
    let mut letters = text.chars();
    match (letters.next(), letters.next()) {
        (Some(lane), None) => Ok(lane),
        _ => Err(format!("a lane is one letter, not {text:?}")),
    }
}

impl Disposition {
    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "required" => Ok(Self::Required),
            "conditional" => Ok(Self::Conditional),
            "excluded" => Ok(Self::Excluded),
            other => Err(format!("unknown disposition {other:?}")),
        }
    }
}

pub fn load_suites(path: &Path) -> Result<Suites, String> {
    let mut suites = Suites::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let (fields, owns) = match fields[..] {
            [ref fields @ .., owns] if fields.len() == 5 => (fields, owns.split(',').map(str::to_owned).collect()),
            ref fields => (fields, Vec::new()),
        };
        let [script, lane, row, disposition, note] = fields[..] else {
            return Err(format!("{}:{line}: expected 5 or 6 columns", path.display()));
        };
        let at = |e: String| format!("{}:{line}: {e}", path.display());
        let disposition = Disposition::parse(disposition).map_err(at)?;
        if disposition != Disposition::Required && note.is_empty() {
            return Err(format!("{}:{line}: {script} needs a reason", path.display()));
        }
        let suite = Suite { lane: parse_lane(lane).map_err(at)?, row: row.to_owned(), disposition, owns };
        if suites.insert(script.to_owned(), suite).is_some() {
            return Err(format!("{}:{line}: {script} is listed twice", path.display()));
        }
    }
    Ok(suites)
}

/// What the pinned oracle does with one script on this platform.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Baseline {
    pub seconds: u64,
    pub plan: u32,
    /// The denominator: cases the oracle itself passes, every time.
    pub required: Cases,
    pub skipped: Cases,
    /// Commands the script starts, directly or through other commands.
    pub invokes: BTreeSet<String>,
    /// The cases that call an excluded command, by command, as the router's trace showed them.
    pub calls: BTreeMap<String, Cases>,
    /// Cases `ExcludedCases::excuse` took out of `required`.
    pub excused: Cases,
}

pub type Baselines = BTreeMap<String, Baseline>;

pub fn load_baseline(path: &Path) -> Result<Baselines, String> {
    let mut baselines = Baselines::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let (fields, calls) = match fields[..] {
            [ref fields @ .., calls] if fields.len() == 6 => (fields, calls),
            ref fields => (fields, ""),
        };
        let [script, seconds, plan, required, skipped, invokes] = fields[..] else {
            return Err(format!("{}:{line}: expected 6 or 7 columns", path.display()));
        };
        let at = |e: String| format!("{}:{line}: {e}", path.display());
        let calls = calls.split_whitespace().map(|entry| {
            let (command, cases) = entry.split_once('=').ok_or_else(|| format!("bad entry {entry:?}"))?;
            Ok((command.to_owned(), ranges::parse(cases)?))
        });
        baselines.insert(
            script.to_owned(),
            Baseline {
                seconds: seconds.parse().map_err(|_| at("bad seconds".into()))?,
                plan: plan.parse().map_err(|_| at("bad plan".into()))?,
                required: ranges::parse(required).map_err(at)?,
                skipped: ranges::parse(skipped).map_err(at)?,
                invokes: invokes.split(' ').filter(|c| !c.is_empty()).map(str::to_owned).collect(),
                calls: calls.collect::<Result<_, String>>().map_err(at)?,
                excused: Cases::new(),
            },
        );
    }
    Ok(baselines)
}

/// Every platform's and profile's baseline: the files beside `path`.
pub fn load_all_baselines(path: &Path) -> Result<Vec<Baselines>, String> {
    let directory = path.parent().ok_or("the baseline has no directory")?;
    let fail = |e: std::io::Error| format!("{}: {e}", directory.display());
    let mut all = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(fail)? {
        let path = entry.map_err(fail)?.path();
        if path.extension().is_some_and(|extension| extension == "tsv") {
            all.push(load_baseline(&path)?);
        }
    }
    Ok(all)
}

pub fn save_baseline(path: &Path, baselines: &Baselines) -> Result<(), String> {
    let mut out =
        String::from("# script\tseconds\tplan\trequired\tskipped-by-oracle\tinvokes\tcalls-to-excluded-commands\n");
    for (script, b) in baselines {
        let _ = write!(
            out,
            "{script}\t{}\t{}\t{}\t{}\t{}",
            b.seconds,
            b.plan,
            ranges::render(&b.required.union(&b.excused).copied().collect()),
            ranges::render(&b.skipped),
            b.invokes.iter().map(String::as_str).collect::<Vec<_>>().join(" ")
        );
        let calls: Vec<String> =
            b.calls.iter().map(|(command, cases)| format!("{command}={}", ranges::render(cases))).collect();
        let _ = if calls.is_empty() { writeln!(out) } else { writeln!(out, "\t{}", calls.join(" ")) };
    }
    write(path, &out)
}

/// In place of a command: the owner gave the case up although no excluded command is involved.
const WAIVED: &str = "waived";

/// Cases of one required script whose subject is a command the owner excluded, or that the owner
/// waived.
#[derive(Debug)]
pub struct ExcludedCases {
    pub script: String,
    pub cases: Cases,
    pub command: String,
}

pub fn load_excluded_cases(path: &Path) -> Result<Vec<ExcludedCases>, String> {
    let mut all = Vec::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let [script, cases, command, reason] = fields[..] else {
            return Err(format!("{}:{line}: expected 4 columns", path.display()));
        };
        if reason.trim().is_empty() {
            return Err(format!("{}:{line}: {script} needs a reason", path.display()));
        }
        let cases = ranges::parse(cases).map_err(|e| format!("{}:{line}: {e}", path.display()))?;
        all.push(ExcludedCases { script: script.to_owned(), cases, command: command.to_owned() });
    }
    Ok(all)
}

impl ExcludedCases {
    /// Why the row can excuse nothing, whatever its cases do.
    fn obstacle(&self, commands: &GitCommands, suites: &Suites) -> Option<String> {
        let Self { script, command, .. } = self;
        let excluded = |command: &GitCommand| command.disposition == Disposition::Excluded;
        if command != WAIVED && !commands.get(command).is_some_and(excluded) {
            return Some(format!("{script}: {command} is not an excluded command"));
        }
        if suites.get(script).is_none_or(|suite| suite.disposition != Disposition::Required) {
            return Some(format!("{script} is not a required script"));
        }
        None
    }

    /// The listed cases that the oracle passes and that were waived or seen to call the command.
    fn proven(&self, baseline: &Baseline) -> Cases {
        let calls = baseline.calls.get(&self.command);
        let listed = self.cases.iter().filter(|case| baseline.required.contains(case));
        let called = |case: &u32| calls.is_some_and(|calls| calls.contains(case));
        listed.filter(|case| self.command == WAIVED || called(case)).copied().collect()
    }

    /// Takes the proven cases out of `required`, so no score, debt or regression counts them.
    pub fn excuse(&self, commands: &GitCommands, suites: &Suites, baselines: &mut Baselines) {
        if self.obstacle(commands, suites).is_some() {
            return;
        }
        if let Some(baseline) = baselines.get_mut(&self.script) {
            for case in self.proven(baseline) {
                baseline.required.remove(&case);
                baseline.excused.insert(case);
            }
        }
    }

    /// What is wrong with the row, given every committed baseline as it was measured. One proof
    /// is enough, because each platform skips other cases.
    pub fn problems(&self, commands: &GitCommands, suites: &Suites, measured: &[Baselines]) -> Vec<String> {
        if let Some(obstacle) = self.obstacle(commands, suites) {
            return vec![obstacle];
        }
        let Self { script, command, .. } = self;
        let baselines: Vec<&Baseline> = measured.iter().filter_map(|baselines| baselines.get(script)).collect();
        let mut unknown = self.cases.clone();
        let mut unproven = self.cases.clone();
        for baseline in baselines {
            unknown.retain(|case| !baseline.required.contains(case));
            let proven = self.proven(baseline);
            unproven.retain(|case| !proven.contains(case));
        }
        unproven.retain(|case| !unknown.contains(case));
        let mut problems = Vec::new();
        if self.cases.is_empty() {
            problems.push(format!("{script}: the row for {command} names no case"));
        }
        if !unknown.is_empty() {
            problems.push(format!("{script}: no baseline has case {}", ranges::render(&unknown)));
        }
        if !unproven.is_empty() {
            problems.push(format!("{script}: no measured call of {command} in case {}", ranges::render(&unproven)));
        }
        problems
    }
}

/// Debt that no unit can clear yet.
#[derive(Debug)]
pub struct Waiting {
    pub script: String,
    pub cases: Cases,
    /// A command, `coordinator` or `owner`.
    pub on: String,
    pub reason: String,
}

pub fn load_waiting(path: &Path) -> Result<Vec<Waiting>, String> {
    let mut all = Vec::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let [script, cases, on, reason] = fields[..] else {
            return Err(format!("{}:{line}: expected 4 columns", path.display()));
        };
        let cases = ranges::parse(cases).map_err(|e| format!("{}:{line}: {e}", path.display()))?;
        all.push(Waiting { script: script.to_owned(), cases, on: on.to_owned(), reason: reason.to_owned() });
    }
    Ok(all)
}

impl Waiting {
    pub fn is_open(&self, implemented: &BTreeSet<String>) -> bool {
        !implemented.contains(&self.on)
    }

    pub fn problems(&self, commands: &GitCommands, suites: &Suites) -> Vec<String> {
        let Self { script, cases, on, reason } = self;
        let mut problems = Vec::new();
        if !suites.contains_key(script) {
            problems.push(format!("waiting: {script} is not a script"));
        }
        if cases.is_empty() || reason.trim().is_empty() {
            problems.push(format!("waiting: {script} needs cases and a reason"));
        }
        let lands = commands.get(on).is_some_and(|command| command.disposition == Disposition::Required);
        if !lands && !["coordinator", "owner"].contains(&on.as_str()) {
            problems.push(format!("waiting: {script} waits for {on}, which nobody will do"));
        }
        problems
    }
}

/// The cases of `script` that no unit can clear yet.
pub fn waiting_cases(waiting: &[Waiting], implemented: &BTreeSet<String>, script: &str) -> Cases {
    let rows = waiting.iter().filter(|row| row.script == script && row.is_open(implemented));
    rows.flat_map(|row| row.cases.iter().copied()).collect()
}

/// The hybrid ratchet: required cases that fail because an xgit command is wrong.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Debt {
    /// The commands that had landed when the file was written.
    pub implemented: BTreeSet<String>,
    /// Those that have not been in a full run yet, so scripts that call them may hold
    /// failures nobody has seen.
    pub unswept: BTreeSet<String>,
    pub cases: BTreeMap<String, Cases>,
}

const IMPLEMENTED: &str = "# implemented:";
const UNSWEPT: &str = "# not in a full run yet:";

pub fn load_debt(path: &Path) -> Result<Debt, String> {
    let mut debt = Debt::default();
    if !path.exists() {
        return Ok(debt);
    }
    let text = read(path)?;
    let names = |label: &str| -> Result<BTreeSet<String>, String> {
        let names = text.lines().find_map(|line| line.strip_prefix(label));
        let names = names.ok_or_else(|| format!("{}: no {label:?} line", path.display()))?;
        Ok(names.split_whitespace().map(str::to_owned).collect())
    };
    debt.implemented = names(IMPLEMENTED)?;
    debt.unswept = names(UNSWEPT)?;
    debt.cases = script_cases(path, &text)?;
    Ok(debt)
}

pub fn save_debt(path: &Path, debt: &Debt) -> Result<(), String> {
    let line = |label: &str, names: &BTreeSet<String>| {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        format!("{label} {}\n", names.join(" "))
    };
    let header = line(IMPLEMENTED, &debt.implemented) + &line(UNSWEPT, &debt.unswept) + "# script\tfailing\n";
    write(path, &(header + &render_cases(&debt.cases)))
}

pub type Passing = BTreeMap<String, Cases>;

/// A missing file is an empty ratchet: nothing has been landed for that profile yet.
pub fn load_passing(path: &Path) -> Result<Passing, String> {
    if !path.exists() {
        return Ok(Passing::new());
    }
    script_cases(path, &read(path)?)
}

pub fn save_passing(path: &Path, passing: &Passing) -> Result<(), String> {
    write(path, &("# script\tpassing\n".to_owned() + &render_cases(passing)))
}

fn script_cases(path: &Path, text: &str) -> Result<BTreeMap<String, Cases>, String> {
    let mut all = BTreeMap::new();
    for (line, fields) in rows(text) {
        let [script, cases] = fields[..] else {
            return Err(format!("{}:{line}: expected 2 columns", path.display()));
        };
        let cases = ranges::parse(cases).map_err(|e| format!("{}:{line}: {e}", path.display()))?;
        all.insert(script.to_owned(), cases);
    }
    Ok(all)
}

fn render_cases(all: &BTreeMap<String, Cases>) -> String {
    let mut out = String::new();
    for (script, cases) in all.iter().filter(|(_, cases)| !cases.is_empty()) {
        let _ = writeln!(out, "{script}\t{}", ranges::render(cases));
    }
    out
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let partial = path.with_extension(format!("tsv.{}.partial", std::process::id()));
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn rows(text: &str) -> impl Iterator<Item = (usize, Vec<&str>)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(|(index, line)| (index + 1, line.split('\t').collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(disposition: Disposition) -> GitCommand {
        GitCommand { lane: 'I', disposition, needs: Vec::new(), modules: Vec::new(), note: String::new() }
    }

    fn fixture() -> (GitCommands, Suites, Baselines) {
        let commands = [("bugreport", Disposition::Excluded), ("log", Disposition::Required)];
        let suites = [("t1", Disposition::Required), ("t2", Disposition::Excluded)];
        let baseline = Baseline {
            required: Cases::from([1, 2, 3]),
            skipped: Cases::from([4]),
            calls: ["bugreport", "log"].map(|name| (name.to_owned(), Cases::from([2, 4]))).into(),
            ..Default::default()
        };
        (
            commands.map(|(name, disposition)| (name.to_owned(), command(disposition))).into(),
            suites
                .map(|(name, disposition)| {
                    (name.to_owned(), Suite { lane: 'I', row: String::new(), disposition, owns: Vec::new() })
                })
                .into(),
            ["t1", "t2"].map(|name| (name.to_owned(), baseline.clone())).into(),
        )
    }

    fn row(script: &str, cases: &[u32], command: &str) -> ExcludedCases {
        ExcludedCases { script: script.into(), cases: cases.iter().copied().collect(), command: command.into() }
    }

    #[test]
    fn a_case_that_calls_an_excluded_command_stops_counting() {
        let (commands, suites, mut baselines) = fixture();
        let listed = row("t1", &[2], "bugreport");
        assert!(listed.problems(&commands, &suites, &[baselines.clone()]).is_empty());
        listed.excuse(&commands, &suites, &mut baselines);
        assert_eq!(baselines["t1"].required, Cases::from([1, 3]));
        assert_eq!(baselines["t1"].excused, Cases::from([2]));
    }

    #[test]
    fn a_waived_case_stops_counting_without_a_call() {
        let (commands, suites, mut baselines) = fixture();
        let listed = row("t1", &[1], "waived");
        assert!(listed.problems(&commands, &suites, &[baselines.clone()]).is_empty());
        listed.excuse(&commands, &suites, &mut baselines);
        assert_eq!(baselines["t1"].required, Cases::from([2, 3]));
        assert_eq!(baselines["t2"].required, Cases::from([1, 2, 3]));
    }

    #[test]
    fn no_other_row_passes_lint_or_excuses_a_failure() {
        let (commands, suites, measured) = fixture();
        for (listed, problem) in [
            (row("t1", &[2], "log"), "not an excluded command"),
            (row("t1", &[2], "nonsense"), "not an excluded command"),
            (row("t2", &[2], "bugreport"), "not a required script"),
            (row("t9", &[2], "bugreport"), "not a required script"),
            (row("t2", &[2], "waived"), "not a required script"),
            (row("t1", &[4], "waived"), "no baseline has case 4"),
            (row("t1", &[4], "bugreport"), "no baseline has case 4"),
            (row("t1", &[9], "bugreport"), "no baseline has case 9"),
            (row("t1", &[1], "bugreport"), "no measured call of bugreport in case 1"),
            (row("t1", &[], "bugreport"), "names no case"),
        ] {
            let problems = listed.problems(&commands, &suites, std::slice::from_ref(&measured));
            assert!(problems.len() == 1 && problems[0].contains(problem), "{listed:?}: {problems:?}");
            let mut baselines = measured.clone();
            listed.excuse(&commands, &suites, &mut baselines);
            assert_eq!(baselines, measured, "{listed:?}");
        }
    }

    #[test]
    fn debt_waits_until_its_command_lands() {
        let (commands, suites, _) = fixture();
        let row = |on: &str| Waiting {
            script: "t1".into(),
            cases: Cases::from([1, 2]),
            on: on.into(),
            reason: "x".into(),
        };
        let rows = [row("log")];
        assert_eq!(waiting_cases(&rows, &BTreeSet::new(), "t1"), Cases::from([1, 2]));
        assert!(waiting_cases(&rows, &BTreeSet::new(), "t2").is_empty());
        assert!(waiting_cases(&rows, &BTreeSet::from(["log".to_owned()]), "t1").is_empty());
        for on in ["log", "owner", "coordinator"] {
            assert!(row(on).problems(&commands, &suites).is_empty(), "{on}");
        }
        for on in ["bugreport", "nonsense"] {
            assert_eq!(row(on).problems(&commands, &suites).len(), 1, "{on}");
        }
    }

    #[test]
    fn a_proof_from_one_platform_excuses_nothing_on_another() {
        let (commands, suites, proven) = fixture();
        let mut unproven = proven.clone();
        unproven.get_mut("t1").unwrap().calls.clear();
        let listed = row("t1", &[2], "bugreport");
        assert!(listed.problems(&commands, &suites, &[unproven.clone(), proven]).is_empty());
        let before = unproven.clone();
        listed.excuse(&commands, &suites, &mut unproven);
        assert_eq!(unproven, before);
    }

    #[test]
    fn a_saved_baseline_keeps_the_excused_cases_and_the_proof() {
        let (commands, suites, measured) = fixture();
        let mut baselines = measured.clone();
        row("t1", &[2], "bugreport").excuse(&commands, &suites, &mut baselines);
        let path = std::env::temp_dir().join(format!("conform-baseline-{}.tsv", std::process::id()));
        save_baseline(&path, &baselines).unwrap();
        let loaded = load_baseline(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.unwrap(), measured);
    }
}
