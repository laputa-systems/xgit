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
}

pub type Baselines = BTreeMap<String, Baseline>;

pub fn load_baseline(path: &Path) -> Result<Baselines, String> {
    let mut baselines = Baselines::new();
    let text = read(path)?;
    for (line, fields) in rows(&text) {
        let [script, seconds, plan, required, skipped, invokes] = fields[..] else {
            return Err(format!("{}:{line}: expected 6 columns", path.display()));
        };
        let at = |e: String| format!("{}:{line}: {e}", path.display());
        baselines.insert(
            script.to_owned(),
            Baseline {
                seconds: seconds.parse().map_err(|_| at("bad seconds".into()))?,
                plan: plan.parse().map_err(|_| at("bad plan".into()))?,
                required: ranges::parse(required).map_err(at)?,
                skipped: ranges::parse(skipped).map_err(at)?,
                invokes: invokes.split(' ').filter(|c| !c.is_empty()).map(str::to_owned).collect(),
            },
        );
    }
    Ok(baselines)
}

pub fn save_baseline(path: &Path, baselines: &Baselines) -> Result<(), String> {
    let mut out = String::from("# script\tseconds\tplan\trequired\tskipped-by-oracle\tinvokes\n");
    for (script, b) in baselines {
        let _ = writeln!(
            out,
            "{script}\t{}\t{}\t{}\t{}\t{}",
            b.seconds,
            b.plan,
            ranges::render(&b.required),
            ranges::render(&b.skipped),
            b.invokes.iter().map(String::as_str).collect::<Vec<_>>().join(" ")
        );
    }
    write(path, &out)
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
