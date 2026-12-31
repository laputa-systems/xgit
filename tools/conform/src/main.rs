mod audit;
mod confine;
mod daemon;
mod diagnose;
mod grade;
mod layout;
mod plan;
mod ranges;
mod runner;
mod tables;
mod tap;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use confine::Confinement;
use layout::{Layout, Profile};
use runner::Subject;
use tables::{Baselines, Disposition, ExcludedCases, GitCommands, Modules, Suites, Waiting};

const USAGE: &str = "\
usage: conform COMMAND [OPTIONS] [SELECTOR...]

  next       list units that are ready, unclaimed and free of module conflicts
  brief      UNIT: print everything needed to work on one unit
  scope      UNIT: the same assignment as a subagent-bridge scope object
  run        grade xgit; exit 1 on a regression or on new debt
  unit       UNIT: the acceptance check; ends in `ACCEPTANCE: met` or `not met`
  audit      [UNIT]: check dependencies, forbidden code and, with UNIT, its scope
  show       SCRIPT CASE: replay up to CASE and print its body and output
  blockers   rank the error messages behind the failures of the last run
  status     print the committed score
  matrix     print the nine-cell pure matrix from the committed baselines and passing files
  pure-matrix run the pure sweep for base, alt and next on this platform, then print the matrix
  self-check delegate to other Gits on purpose and prove that a pure run stops it
  lint       check the tables against the pinned suite
  baseline   record what the oracle passes (coordinator only)

options:
  --command C      select every script that invokes C; repeatable
  --lane L         select scripts or units owned by lane L
  --profile P      base, alt (SHA-256 and reftable) or next (Git 3.0 preview); default base
  --pure           no oracle fallback: the finish line, not the inner loop
  --unconfined     with self-check: leave the isolation out, so the check must fail
  --subject S      with run or show: oracle, or a directory holding another `git`
  --allow-debt     with run: new debt from a newly introduced command is not a failure;
                   with unit: so are failing cases in its own scripts (coordinator only)
  --accept         with run or unit: write the ratchet (coordinator only)
  -j N             parallel scripts; all runs on this machine share one pool of slots
  -n N             rows printed by next and blockers (default 20)

SELECTOR is a script name or a prefix of one: t0001, t1, t3200-branch.
Without a selector, run grades every script that invokes an implemented command.";

pub struct Args {
    pub profile: Profile,
    pub subject: Option<String>,
    pub pure: bool,
    pub unconfined: bool,
    pub commands: Vec<String>,
    pub lane: Option<char>,
    pub allow_debt: bool,
    pub accept: bool,
    pub jobs: usize,
    pub limit: usize,
    pub selectors: Vec<String>,
}

/// The committed tables every subcommand reads.
pub struct Tables {
    pub suites: Suites,
    pub commands: GitCommands,
    pub modules: Modules,
    pub excluded_cases: Vec<ExcludedCases>,
    pub waiting: Vec<Waiting>,
    pub baselines: Baselines,
}

impl Tables {
    pub(crate) fn load(layout: &Layout, profile: Profile) -> Result<Self, String> {
        let mut tables = Self {
            suites: tables::load_suites(&layout.suites())?,
            commands: tables::load_commands(&layout.commands())?,
            modules: tables::load_modules(&layout.modules())?,
            excluded_cases: tables::load_excluded_cases(&layout.excluded_cases())?,
            waiting: tables::load_waiting(&layout.waiting())?,
            baselines: Baselines::new(),
        };
        if layout.baseline(profile).exists() {
            tables.baselines = tables.baseline(layout, profile)?;
        }
        Ok(tables)
    }

    /// A committed baseline without the cases of excluded-cases.tsv.
    pub fn baseline(&self, layout: &Layout, profile: Profile) -> Result<Baselines, String> {
        let mut baselines = tables::load_baseline(&layout.baseline(profile))?;
        for row in &self.excluded_cases {
            row.excuse(&self.commands, &self.suites, &mut baselines);
        }
        Ok(baselines)
    }

    /// Scripts picked by the arguments; excluded ones only when named.
    pub fn select(&self, args: &Args) -> Result<Vec<String>, String> {
        for selector in &args.selectors {
            if !self.suites.keys().any(|script| script.starts_with(selector.as_str())) {
                return Err(format!("no script matches {selector:?}"));
            }
        }
        for command in &args.commands {
            if !self.commands.contains_key(command) {
                return Err(format!("unknown command {command:?}"));
            }
        }
        let named = !args.selectors.is_empty();
        let invokes = |script: &String| {
            self.baselines.get(script).is_some_and(|b| args.commands.iter().any(|c| b.invokes.contains(c)))
        };
        Ok(self
            .suites
            .iter()
            .filter(|(_, suite)| args.lane.is_none_or(|lane| lane == suite.lane))
            .filter(|(script, suite)| match (named, args.commands.is_empty()) {
                (false, true) => suite.disposition != Disposition::Excluded,
                (_, _) => {
                    args.selectors.iter().any(|s| script.starts_with(s.as_str()))
                        || (suite.disposition != Disposition::Excluded && invokes(script))
                }
            })
            .map(|(script, _)| script.clone())
            .collect())
    }
}

fn main() -> ExitCode {
    let raw: Result<Vec<String>, _> = std::env::args_os().skip(1).map(|arg| arg.into_string()).collect();
    let mut raw = raw.unwrap_or_else(|bad| vec![format!("--{}", bad.display())]).into_iter();
    let command = raw.next().unwrap_or_default();
    if ["-h", "--help", "help"].contains(&command.as_str()) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let result = parse(raw).and_then(|mut args| {
        if args.unconfined && command != "self-check" {
            return Err("--unconfined belongs to self-check; nothing is graded without isolation".into());
        }
        let layout = Layout::discover()?;
        runner::stop_on_signals(&layout)?;
        let tables = Tables::load(&layout, args.profile)?;
        match command.as_str() {
            "next" => plan::next(&layout, &tables, &args),
            "brief" => plan::brief(&layout, &tables, &args),
            "scope" => plan::scope(&layout, &tables, &args),
            "status" => plan::status(&layout, &tables),
            "matrix" => plan::matrix(&layout, &tables),
            "pure-matrix" => grade::pure_matrix(&layout, &tables, &args),
            "lint" => plan::lint(&layout, &tables),
            "run" => grade::run(&layout, &tables, &args),
            "unit" => grade::unit(&layout, &tables, &mut args),
            "audit" => audit::audit(&layout, &tables, &args),
            "self-check" => self_check(&layout, &args),
            "baseline" => grade::baseline(&layout, tables, &args),
            "show" => diagnose::show(&layout, &tables, &args),
            "blockers" => diagnose::blockers(&layout, &tables, &args),
            other => Err(format!("unknown command {other:?}\n{USAGE}")),
        }
    });
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("conform: {message}");
            ExitCode::from(2)
        }
    }
}

fn parse(mut raw: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        profile: Profile::Base,
        subject: None,
        pure: false,
        unconfined: false,
        commands: Vec::new(),
        lane: None,
        allow_debt: false,
        accept: false,
        jobs: runner::slots(),
        limit: 20,
        selectors: Vec::new(),
    };
    while let Some(arg) = raw.next() {
        let (name, attached) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        if attached.is_some() && ["--pure", "--unconfined", "--allow-debt", "--accept"].contains(&name) {
            return Err(format!("{name} takes no value"));
        }
        let mut value = || attached.clone().or_else(|| raw.next()).ok_or_else(|| format!("{name} needs a value"));
        match name {
            "--profile" => args.profile = Profile::parse(&value()?)?,
            "--subject" => args.subject = Some(value()?),
            "--pure" => args.pure = true,
            "--unconfined" => args.unconfined = true,
            "--command" => args.commands.push(value()?),
            "--lane" => args.lane = Some(tables::parse_lane(&value()?)?),
            "--allow-debt" => args.allow_debt = true,
            "--accept" => args.accept = true,
            "-j" => args.jobs = value()?.parse().map_err(|_| "-j needs a number")?,
            "-n" => args.limit = value()?.parse().map_err(|_| "-n needs a number")?,
            other if other.starts_with('-') => return Err(format!("unknown option {other}\n{USAGE}")),
            _ => args.selectors.push(arg.trim_end_matches(".sh").to_owned()),
        }
    }
    Ok(args)
}

fn self_check(layout: &Layout, args: &Args) -> Result<ExitCode, String> {
    let bin = layout.subject_bin(args.profile);
    let attempts = Confinement::prepare(layout, args.profile, &bin)?.check(&layout.shared, !args.unconfined)?;
    println!(
        "confined: {attempts} attempts to reach another Git failed, and again from the subject's \
         upload-pack and receive-pack that the daemon fixture started"
    );
    Ok(ExitCode::SUCCESS)
}

pub fn subject(layout: &Layout, args: &Args) -> Result<(Subject, &'static str), String> {
    Ok(match &args.subject {
        Some(name) if name == "oracle" => (Subject::Oracle, "oracle"),
        Some(directory) => (Subject::Pure(PathBuf::from(directory)), "other"),
        None if args.pure => (Subject::Pure(layout.subject_bin(args.profile)), "pure"),
        None => {
            let commands = implemented(layout, args.profile)?;
            (Subject::Routed { xgit: layout.subject_bin(args.profile).join("git"), commands }, "hybrid")
        }
    })
}

/// Asks the built binary, so the router can never disagree with the dispatcher.
pub fn implemented(layout: &Layout, profile: Profile) -> Result<Vec<String>, String> {
    let git = layout.subject_bin(profile).join("git");
    layout::require(&git, if profile == Profile::Next { "make prefix-next" } else { "make prefix" })?;
    let output = Command::new(&git)
        .arg("--list-cmds=implemented")
        .output()
        .map_err(|e| format!("{}: {e}", git.display()))?;
    if !output.status.success() {
        return Err(format!("{} --list-cmds=implemented failed", git.display()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect())
}
