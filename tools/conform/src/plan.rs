use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, ExitCode};

use crate::grade::count_done;
use crate::layout::{self, Layout, Profile};
use crate::ranges;
use crate::tables::{self, Debt, Disposition, GitCommand};
use crate::{Args, Tables};

/// A `hill/<unit>` branch, local or on origin, is the claim. There is no other state.
fn claims() -> Result<BTreeSet<String>, String> {
    let output = Command::new("git")
        .args(["for-each-ref", "--format=%(refname:lstrip=-1)", "refs/heads/hill", "refs/remotes/origin/hill"])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !output.status.success() {
        return Err("cannot list claim branches".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect())
}

/// Every lane adds a line here, so a change to them says nothing about what it affects.
pub const INDEX_FILES: [&str; 2] = ["crates/xgit-cli/src/commands/mod.rs", "crates/xgit-core/src/lib.rs"];

pub fn command_path(command: &str) -> String {
    format!("crates/xgit-cli/src/commands/{}.rs", command.replace("--", "_").replace('-', "_"))
}

/// A module is one file, or a directory once it outgrows that.
pub fn module_paths(module: &str) -> [String; 2] {
    let module = module.replace('-', "_");
    [format!("crates/xgit-core/src/{module}.rs"), format!("crates/xgit-core/src/{module}/")]
}

/// A module name, as opposed to a repository path a row names directly.
fn is_module(name: &str) -> bool {
    !name.contains('/') && !name.contains('.')
}

/// What nobody else may write while `unit` is claimed.
fn exclusive<'a>(tables: &'a Tables, unit: &str) -> &'a [String] {
    match (tables.commands.get(unit), tables.suites.get(unit)) {
        (Some(command), _) => &command.modules,
        (None, Some(suite)) => &suite.owns,
        (None, None) => &[],
    }
}

/// The modules a unit may write, and other files that its row names by path. A script unit
/// has the modules of the landed commands it calls, except those of other claims.
fn writable<'a>(
    tables: &'a Tables,
    debt: &Debt,
    claimed: &BTreeSet<String>,
    unit: &str,
) -> BTreeSet<&'a String> {
    let mut names: BTreeSet<&String> = exclusive(tables, unit).iter().collect();
    if tables.commands.contains_key(unit) {
        return names;
    }
    let invokes = tables.baselines.get(unit).map(|b| b.invokes.clone()).unwrap_or_default();
    let commands = debt.implemented.intersection(&invokes).filter_map(|name| tables.commands.get(name));
    names.extend(commands.flat_map(|command| &command.modules));
    for claim in claimed.iter().filter(|claim| *claim != unit) {
        for name in exclusive(tables, claim) {
            names.remove(name);
        }
    }
    names
}

/// A command and everything it needs, directly or not.
pub fn closure<'a>(tables: &'a Tables, command: &'a str) -> BTreeSet<&'a str> {
    let mut found = BTreeSet::new();
    let mut open = vec![command];
    while let Some(name) = open.pop() {
        if found.insert(name) {
            let needs = tables.commands.get(name).map_or(&[][..], |command| &command.needs);
            open.extend(needs.iter().map(String::as_str));
        }
    }
    found
}

/// The files a lane may change. A script unit also owns the landed commands its script calls.
pub fn owned_paths(layout: &Layout, tables: &Tables, unit: &str) -> Result<BTreeSet<String>, String> {
    let mut owned = BTreeSet::from(["docs/provenance.tsv".to_owned()]);
    let debt = tables::load_debt(&layout.debt(Profile::Base))?;
    if tables.commands.contains_key(unit) {
        owned.insert(command_path(unit));
    } else if tables.suites.contains_key(unit) {
        let invokes = tables.baselines.get(unit).map(|b| b.invokes.clone()).unwrap_or_default();
        owned.extend(debt.implemented.intersection(&invokes).map(|name| command_path(name)));
    } else {
        return Err(format!("{unit:?} is neither a command nor a full script name"));
    }
    if tables.commands.contains_key(unit) || !exclusive(tables, unit).is_empty() {
        owned.extend(INDEX_FILES.map(str::to_owned));
    }
    for name in writable(tables, &debt, &claims()?, unit) {
        if is_module(name) {
            owned.extend(module_paths(name));
        } else {
            owned.insert(name.clone());
        }
    }
    Ok(owned)
}

/// Scripts named after a command are where its behavior is specified.
pub fn home_scripts<'a>(tables: &'a Tables, command: &str) -> Vec<&'a String> {
    tables
        .baselines
        .iter()
        .filter(|(script, baseline)| {
            let title = script.split_once('-').map_or("", |(_, title)| title);
            let named = title.strip_prefix(command).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'));
            named && baseline.invokes.contains(command) && !baseline.required.is_empty()
        })
        .map(|(script, _)| script)
        .collect()
}

/// Why a command cannot start yet; empty when it can.
fn obstacles(tables: &Tables, debt: &Debt, claimed: &BTreeSet<String>, command: &GitCommand) -> Vec<String> {
    let waiting = command.needs.iter().filter(|need| !debt.implemented.contains(*need));
    let mut obstacles: Vec<String> = waiting.map(|need| format!("needs {need}")).collect();
    for unit in claimed {
        for module in command.modules.iter().filter(|module| exclusive(tables, unit).contains(module)) {
            obstacles.push(format!("{unit} is writing module {module}"));
        }
    }
    obstacles
}

pub fn next(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let debt = tables::load_debt(&layout.debt(args.profile))?;
    let claimed = claims()?;
    let lane = |lane: char| args.lane.is_none_or(|wanted| wanted == lane);

    // Debt in one lane usually has one cause, so one debt unit per lane is open at a time.
    let busy: BTreeSet<char> =
        claimed.iter().filter_map(|unit| Some(tables.suites.get(unit)?.lane)).collect();
    let writing: BTreeSet<&String> = claimed
        .iter()
        .filter(|unit| tables.suites.contains_key(*unit))
        .flat_map(|unit| writable(tables, &debt, &claimed, unit))
        .collect();
    let mut fixes: Vec<(usize, &String, char)> = debt
        .cases
        .iter()
        .filter(|(script, _)| !claimed.contains(*script))
        .filter_map(|(script, cases)| {
            let waiting = tables::waiting_cases(&tables.waiting, &debt.implemented, script);
            let open = cases.difference(&waiting).count();
            (open > 0).then_some((open, script, tables.suites.get(script)?.lane))
        })
        .filter(|(_, script, owner)| {
            lane(*owner) && !busy.contains(owner) && writable(tables, &debt, &claimed, script).is_disjoint(&writing)
        })
        .collect();
    fixes.sort();
    println!("debt: landed commands with failing cases ({} scripts)", fixes.len());
    for (cases, script, owner) in fixes.iter().take(args.limit) {
        println!("  {script:<46} lane {owner}  {cases:>4} cases");
    }

    let waiting = tables.waiting.iter().filter(|row| row.is_open(&debt.implemented));
    let mut reasons: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for row in waiting {
        reasons.entry(&row.on).or_default().insert(&row.script);
    }
    let reasons: Vec<String> = reasons.iter().map(|(on, scripts)| format!("{on} {}", scripts.len())).collect();
    println!("waiting, by script count (conformance/waiting.tsv): {}", reasons.join(", "));

    let mut ready = Vec::new();
    let mut blocked = 0;
    for (name, command) in &tables.commands {
        let open = command.disposition == Disposition::Required
            && lane(command.lane)
            && !debt.implemented.contains(name)
            && !claimed.contains(name);
        if !open {
            continue;
        }
        if !obstacles(tables, &debt, &claimed, command).is_empty() {
            blocked += 1;
            continue;
        }
        let waits = |other: &&String| *other != name && closure(tables, other).contains(name.as_str());
        let unlocks = tables.commands.keys().filter(waits).count();
        let scripts = tables.baselines.values().filter(|b| b.invokes.contains(name)).count();
        ready.push((std::cmp::Reverse((unlocks, scripts)), name, command));
    }
    ready.sort_by_key(|(rank, name, _)| (*rank, *name));
    println!("commands: ready to implement ({}; {blocked} more wait on these or on open claims)", ready.len());
    for (std::cmp::Reverse((unlocks, scripts)), name, command) in ready.iter().take(args.limit) {
        println!(
            "  {name:<24} lane {}  unlocks {unlocks:>3}  used by {scripts:>4} scripts  {}",
            command.lane, command.note
        );
    }
    println!("claimed: {}", if claimed.is_empty() { "none".into() } else { Vec::from_iter(claimed).join(" ") });
    Ok(ExitCode::SUCCESS)
}

pub fn brief(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let [unit] = &args.selectors[..] else {
        return Err("brief needs one UNIT: a command or a full script name".into());
    };
    let debt = tables::load_debt(&layout.debt(args.profile))?;
    let donor = tables::load_passing(&layout.donor())?;
    let score = |script: &String| {
        let required = &tables.baselines[script].required;
        format!("{:<46} {:>4} cases, donor passes {}", script, required.len(), count_done(donor.get(script), required))
    };
    let sources = layout.shared.join("src");
    let existing = |label: &str, paths: Vec<String>| {
        for path in paths {
            let full = sources.join(&path);
            if full.exists() {
                println!("  {label:<22} {}", full.display());
            }
        }
    };

    if let Some(command) = tables.commands.get(unit) {
        let source = unit.replace('-', "_");
        println!("UNIT {unit}: implement `git {unit}` (lane {}) {}", command.lane, command.note);
        for obstacle in obstacles(tables, &debt, &BTreeSet::new(), command) {
            println!("  NOT READY: {obstacle}");
        }
        print_owned(layout, tables, unit)?;
        println!("  In mod.rs and lib.rs, add only the `mod` line and the table row for this unit.");
        print_modules(layout, tables, &command.modules.iter().collect());
        println!("\nRead first:");
        existing("specification", vec![format!("git/Documentation/git-{unit}.adoc")]);
        existing("upstream behavior", vec![
            format!("git/builtin/{unit}.c"),
            format!("git/git-{unit}.sh"),
            format!("git/{unit}.c"),
        ]);
        existing("donor, GPL CLI", vec![format!("grit-git/grit-git/src/commands/{source}.rs")]);
        let homes = home_scripts(tables, unit);
        println!("\nHome scripts: all required cases here must pass.");
        for script in &homes {
            println!("  {}", score(script));
        }
        if homes.is_empty() {
            println!("  none; the scripts that call it are its specification");
        }
        let callers = tables.baselines.values().filter(|b| b.invokes.contains(unit)).count();
        println!("\nInner loop:   make prefix && target/debug/conform run {}", if homes.is_empty() {
            format!("--command {unit}")
        } else {
            homes.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ")
        });
        println!("Acceptance:   make unit UNIT={unit}   (a sample of the {callers} scripts that call it)");
    } else if let Some(suite) = tables.suites.get(unit) {
        let failing = debt.cases.get(unit).cloned().unwrap_or_default();
        println!("UNIT {unit}: fix the landed commands behind these failures (lane {}, {})", suite.lane, suite.row);
        println!("  failing cases: {}", ranges::render(&failing));
        for row in tables.waiting.iter().filter(|row| row.script == *unit && row.is_open(&debt.implemented)) {
            println!("  leave alone:   {}, waiting for {}: {}", ranges::render(&row.cases), row.on, row.reason);
        }
        if let Some(baseline) = tables.baselines.get(unit) {
            let ours: Vec<&str> =
                baseline.invokes.intersection(&debt.implemented).map(String::as_str).collect();
            println!("  xgit commands it calls: {}", ours.join(" "));
            println!("  {}", score(unit));
        }
        print_owned(layout, tables, unit)?;
        print_modules(layout, tables, &writable(tables, &debt, &claims()?, unit));
        println!("\nRead first:");
        existing("script", vec![format!("git/t/{unit}.sh")]);
        println!("\nInner loop:   make prefix && target/debug/conform run {unit}");
        println!("Acceptance:   make unit UNIT={unit}   (no failing case left in {unit}, except those to leave alone)");
    } else {
        return Err(format!("{unit:?} is neither a command nor a script"));
    }
    println!("Diagnose:     target/debug/conform show SCRIPT CASE   (add --subject oracle to compare)");
    println!("Rules:        docs/hillclimb.md");
    Ok(ExitCode::SUCCESS)
}

/// The same assignment as `brief`, as the scope object `subagent-bridge` takes.
pub fn scope(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let [unit] = &args.selectors[..] else {
        return Err("scope needs one UNIT: a command or a full script name".into());
    };
    // The bridge starts a worker only at its lane's current commit.
    let resolve = |name: &str| {
        let output = Command::new("git").args(["rev-parse", "-q", "--verify", name]).output();
        let output = output.map_err(|e| format!("git: {e}"))?;
        Ok::<_, String>(output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    };
    let base = match resolve(&format!("refs/heads/hill/{unit}"))? {
        Some(base) => base,
        None => resolve("refs/heads/main")?.ok_or("no main branch")?,
    };
    let paths: Vec<String> = owned_paths(layout, tables, unit)?.iter().map(|path| format!("{path:?}")).collect();
    println!(
        "{{\"base_revision\": \"{base}\", \"writable_paths\": [{}], \"attempt_limit\": 2, \
         \"acceptance_proof\": \"make unit UNIT={unit} exits 0 and ends in ACCEPTANCE: met\", \
         \"stop_on\": \"any condition under 'Stop and report' in docs/hillclimb.md\"}}",
        paths.join(", ")
    );
    Ok(ExitCode::SUCCESS)
}

/// The modules this unit builds, and the ones already there to call.
fn print_modules(layout: &Layout, tables: &Tables, owned: &BTreeSet<&String>) {
    let written = |module: &str| {
        module_paths(module).into_iter().find(|path| layout.worktree.join(path).exists())
    };
    println!("\nModules you own. Later units call and extend them, so whatever part you write behaves exactly as upstream");
    println!("or refuses; no approximations. Shared concepts go here, not in the command file:");
    for (name, module) in tables.modules.iter().filter(|(name, _)| owned.contains(name)) {
        let state = if written(name).is_some() { "extend" } else { "create" };
        println!("  {state} {name}: {}", module.holds);
        for path in &module.upstream {
            println!("    upstream  {}", layout.shared.join("src/git").join(path).display());
        }
        for path in &module.donor {
            println!("    donor     {}", layout.shared.join("src/grit/grit-lib/src").join(path).display());
        }
    }
    println!("\nModules already written. Call them; never write your own version:");
    for (name, module) in tables.modules.iter().filter(|(name, _)| !owned.contains(name)) {
        if let Some(path) = written(name) {
            println!("  {path}: {}", module.holds);
        }
    }
    println!("  docs/hillclimb.md, \"Shared code\", lists the basic ones");
    println!("Anything else in conformance/modules.tsv belongs to a later unit. If you need it, stop and report.");
}

fn print_owned(layout: &Layout, tables: &Tables, unit: &str) -> Result<(), String> {
    println!("\nYou own, and may create or edit, only:");
    for path in owned_paths(layout, tables, unit)? {
        println!("  {path}");
    }
    Ok(())
}

pub fn status(layout: &Layout, tables: &Tables) -> Result<ExitCode, String> {
    let required: Vec<&String> = tables
        .commands
        .iter()
        .filter(|(_, command)| command.disposition == Disposition::Required)
        .map(|(name, _)| name)
        .collect();
    for profile in Profile::ALL {
        let debt = tables::load_debt(&layout.debt(profile))?;
        let landed = required.iter().filter(|name| debt.implemented.contains(**name)).count();
        let owed: usize = debt.cases.values().map(ranges::Cases::len).sum();
        println!(
            "{}: commands {landed}/{} landed, {} not in a full run yet, debt {owed} cases in {} scripts",
            profile.name(),
            required.len(),
            debt.unswept.len(),
            debt.cases.len()
        );
        pure_score(layout, tables, profile)?;
    }
    let undecided = |disposition: Disposition| disposition == Disposition::Conditional;
    println!(
        "undecided scope: {} commands, {} scripts",
        tables.commands.values().filter(|c| undecided(c.disposition)).count(),
        tables.suites.values().filter(|s| undecided(s.disposition)).count()
    );
    Ok(ExitCode::SUCCESS)
}

fn pure_score(layout: &Layout, tables: &Tables, profile: Profile) -> Result<(), String> {
    if !layout.baseline(profile).exists() {
        println!("  no baseline for {}", layout::platform());
        return Ok(());
    }
    let baselines = tables.baseline(layout, profile)?;
    let excused: usize = baselines.values().map(|baseline| baseline.excused.len()).sum();
    println!("  not counted: {excused} cases, waived or about an excluded command");
    let passing = tables::load_passing(&layout.passing(profile))?;
    let mut lanes: BTreeMap<char, [usize; 4]> = BTreeMap::new();
    for (script, baseline) in &baselines {
        let Some(suite) = tables.suites.get(script) else { continue };
        if suite.disposition != Disposition::Required || baseline.required.is_empty() {
            continue;
        }
        let done = count_done(passing.get(script), &baseline.required);
        for lane in [suite.lane, '*'] {
            let row = lanes.entry(lane).or_default();
            row[0] += done;
            row[1] += baseline.required.len();
            row[2] += usize::from(done == baseline.required.len());
            row[3] += 1;
        }
    }
    println!("  pure score, no oracle in reach:");
    for (lane, [done, total, green, scripts]) in lanes {
        let percent = 100.0 * done as f64 / total.max(1) as f64;
        println!("  {lane}  {done:>6}/{total:<6} {percent:>5.1}%  scripts {green}/{scripts}");
    }
    Ok(())
}

/// The nine-cell pure matrix: every platform and profile's pure passing cases over the
/// required cases of its committed baseline. The matrix is the authoritative correctness
/// ratchet; a missing cell is a failure.
pub fn matrix(layout: &Layout, tables: &Tables) -> Result<ExitCode, String> {
    const PLATFORMS: [&str; 3] = ["macos-aarch64", "linux-x86_64", "linux-aarch64"];
    let mut complete = true;
    println!(
        "{:<15} {:<5} {:>8} {:>8} {:>8}  {:>7}",
        "platform", "prof", "passing", "required", "percent", "green"
    );
    for platform in PLATFORMS {
        for profile in Profile::ALL {
            let name = profile.name();
            let baseline_path = layout.worktree.join(format!("conformance/baseline/{name}.{platform}.tsv"));
            let passing_path = layout.worktree.join(format!("conformance/passing/{name}.{platform}.tsv"));
            if !baseline_path.exists() {
                println!("{platform:<15} {name:<5} {:>8} {:>8} {:>8}  (no baseline)", "-", "-", "-");
                complete = false;
                continue;
            }
            let mut baselines = tables::load_baseline(&baseline_path)?;
            for row in &tables.excluded_cases {
                row.excuse(&tables.commands, &tables.suites, &mut baselines);
            }
            let passing = tables::load_passing(&passing_path)?;
            let (mut done, mut required, mut green, mut scripts) = (0usize, 0usize, 0usize, 0usize);
            for (script, baseline) in &baselines {
                let Some(suite) = tables.suites.get(script) else { continue };
                if suite.disposition != Disposition::Required || baseline.required.is_empty() {
                    continue;
                }
                let got = crate::grade::count_done(passing.get(script), &baseline.required);
                done += got;
                required += baseline.required.len();
                green += usize::from(got == baseline.required.len());
                scripts += 1;
            }
            if passing_path.exists() {
                let percent = 100.0 * done as f64 / required.max(1) as f64;
                println!("{platform:<15} {name:<5} {done:>8}/{required:<8} {percent:>7.2}%  {green:>3}/{scripts}");
            } else {
                println!("{platform:<15} {name:<5} {:>8}/{required:<8} {:>8}  (no passing file)", "-", "-");
                complete = false;
            }
        }
    }
    Ok(if complete { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

pub fn lint(layout: &Layout, tables: &Tables) -> Result<ExitCode, String> {
    let mut present = BTreeSet::new();
    for directory in [layout.oracle_tree(Profile::Base).join("t"), layout.native_tests()] {
        let entries = std::fs::read_dir(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        for entry in entries {
            let name = entry.map_err(|e| e.to_string())?.file_name().to_string_lossy().into_owned();
            let is_script = matches!(name.as_bytes(), [b't' | b'x', b'0'..=b'9', ..]);
            if let Some(stem) = name.strip_suffix(".sh").filter(|_| is_script) {
                present.insert(stem.to_owned());
            }
        }
    }
    let listed: BTreeSet<String> = tables.suites.keys().cloned().collect();
    let mut problems = Vec::new();
    problems.extend(present.difference(&listed).map(|s| format!("{s} has no lane or disposition")));
    problems.extend(listed.difference(&present).map(|s| format!("{s} is listed but does not exist")));
    for (name, command) in &tables.commands {
        for need in &command.needs {
            match tables.commands.get(need) {
                None => problems.push(format!("{name} needs unknown command {need}")),
                Some(needed)
                    if command.disposition == Disposition::Required
                        && needed.disposition != Disposition::Required =>
                {
                    problems.push(format!("{name} is required but needs {need}, which is not"));
                }
                Some(_) => {}
            }
        }
    }
    let measured = tables::load_all_baselines(&layout.baseline(Profile::Base))?;
    let rows = tables.excluded_cases.iter();
    problems.extend(rows.flat_map(|row| row.problems(&tables.commands, &tables.suites, &measured)));
    problems.extend(tables.waiting.iter().flat_map(|row| row.problems(&tables.commands, &tables.suites)));
    problems.extend(module_problems(layout, tables));
    problems.extend(cycle(tables).map(|name| format!("{name} depends on itself")));
    for profile in Profile::ALL {
        if !layout.baseline(profile).exists() {
            continue;
        }
        let baselines = tables.baseline(layout, profile)?;
        let ratchets = [
            ("pure", tables::load_passing(&layout.passing(profile))?),
            ("debt", tables::load_debt(&layout.debt(profile))?.cases),
        ];
        for (kind, ratchet) in ratchets {
            for (script, cases) in ratchet {
                let required = baselines.get(&script).map(|b| &b.required);
                if required.is_none_or(|required| !cases.is_subset(required)) {
                    problems.push(format!("{} {kind}: {script} names cases that do not count", profile.name()));
                }
            }
        }
    }
    for problem in &problems {
        println!("{problem}");
    }
    Ok(if problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn module_problems(layout: &Layout, tables: &Tables) -> Vec<String> {
    let mut problems = Vec::new();
    let by_scripts = tables.suites.values().flat_map(|suite| &suite.owns).filter(|name| is_module(name));
    let by_commands = tables.commands.values().flat_map(|command| &command.modules).filter(|name| is_module(name));
    let owned: BTreeSet<&String> = by_commands.chain(by_scripts).collect();
    problems.extend(
        owned.iter().filter(|name| !tables.modules.contains_key(**name)).map(|name| format!("module {name} is not in modules.tsv")),
    );
    for (name, module) in &tables.modules {
        if !owned.contains(name) {
            problems.push(format!("no unit writes module {name}"));
        }
        for (root, paths) in [("git", &module.upstream), ("grit/grit-lib/src", &module.donor)] {
            for path in paths.iter().filter(|path| !layout.shared.join("src").join(root).join(path).exists()) {
                problems.push(format!("module {name}: {root}/{path} does not exist"));
            }
        }
    }
    problems
}

/// A command left over after repeatedly removing those with no unresolved needs.
fn cycle(tables: &Tables) -> Option<&String> {
    let mut resolved: BTreeSet<&String> = BTreeSet::new();
    loop {
        let before = resolved.len();
        for (name, command) in &tables.commands {
            if command.needs.iter().all(|need| resolved.contains(need) || !tables.commands.contains_key(need)) {
                resolved.insert(name);
            }
        }
        if resolved.len() == before {
            return tables.commands.keys().find(|name| !resolved.contains(name));
        }
    }
}
