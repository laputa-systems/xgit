//! Rules a script can check, so a reviewer only has to judge the code.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, ExitCode};

use crate::layout::{Layout, Profile};
use crate::plan;
use crate::tables::GitCommand;
use crate::{Args, Tables, tables};

/// Git engines, C libraries for Git's work, and frameworks the dependency policy rules out.
const FORBIDDEN_CRATES: [&str; 24] = [
    "git2", "libgit2-sys", "libz-sys", "libz-ng-sys", "curl", "curl-sys", "openssl", "openssl-sys",
    "native-tls", "ring", "aws-lc-rs", "aws-lc-sys", "tokio", "async-std", "hyper", "reqwest", "ureq",
    "axum", "clap", "bindgen", "cc", "cmake", "puregit", "gitr",
];
const FORBIDDEN_FAMILIES: [&str; 3] = ["gix", "grit", "girt"];

/// Text that only appears in product code when it recognizes the tests, calls another Git,
/// or switches a rule off.
const FORBIDDEN_TEXT: [(&str, &str); 11] = [
    ("test-tool", "product code must not know the test helper"),
    ("trash directory", "product code must not recognize test repositories"),
    ("TRASH_DIRECTORY", "product code must not recognize test repositories"),
    ("TEST_DIRECTORY", "product code must not recognize the test harness"),
    ("GIT_TEST_INSTALLED", "product code must not recognize the test harness"),
    ("CONFORM_", "product code must not recognize the test harness"),
    ("/usr/bin/git", "no delegation to another Git"),
    ("Command::new(\"git", "no delegation to another Git; call the xgit function"),
    ("unsafe_code", "unsafe code needs the coordinator"),
    ("#[ignore", "a test that does not run proves nothing"),
    ("todo!(", "refuse with Error::unsupported instead"),
];

/// The one module that may call the C library. No unit owns it.
const SYSTEM: &str = "crates/xgit-core/src/system.rs";

pub const SUBJECT_LIMIT: usize = 72;

pub fn audit(layout: &Layout, tables: &Tables, args: &Args) -> Result<ExitCode, String> {
    let problems = problems(layout, tables, &args.selectors)?;
    for problem in &problems {
        println!("AUDIT {problem}");
    }
    Ok(if problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// With units, also checks what their lanes changed and how they described their commits.
pub fn problems(layout: &Layout, tables: &Tables, units: &[String]) -> Result<Vec<String>, String> {
    let root = &layout.worktree;
    let mut problems = Vec::new();
    for name in active_dependencies(root)? {
        let family = |family: &&str| name.strip_prefix(*family).is_some_and(|r| r.is_empty() || r.starts_with('-'));
        if FORBIDDEN_CRATES.contains(&name.as_str()) || FORBIDDEN_FAMILIES.iter().any(family) {
            problems.push(format!("Cargo.lock: {name} is not an allowed dependency"));
        }
    }
    let mut knobs = BTreeSet::new();
    for path in git(root, &["ls-files", "-co", "--exclude-standard", "--", "crates/*.rs"])? {
        let text = match std::fs::read_to_string(root.join(&path)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{path}: {error}")),
        };
        problems.extend(inspect(&path, &text));
        knobs.extend(test_variables(&text).map(|name| (name.to_owned(), path.clone())));
    }
    let ledger = std::fs::read_to_string(root.join("docs/provenance.tsv"));
    problems.extend(unattributed(root, &ledger.map_err(|e| format!("docs/provenance.tsv: {e}"))?)?);
    let oracle = layout.oracle_tree(Profile::Base);
    for (name, path) in knobs {
        let found = git(&oracle, &["grep", "-lwF", &name, "--", "*.c", "*.h", "*.sh", ":!t/"])?;
        if found.is_empty() {
            problems.push(format!("{path}: upstream does not read {name}"));
        }
    }
    if !units.is_empty() {
        let mut owned = Vec::new();
        for unit in units {
            owned.extend(plan::owned_paths(layout, tables, unit)?);
        }
        for path in changed_paths(root)? {
            if !owned.iter().any(|owned| covers(owned, &path)) {
                problems.push(format!("{path}: outside the paths that {} may change", units.join(", ")));
            }
        }
    }
    for unit in units {
        let branch = format!("hill/{unit}");
        if !git(root, &["for-each-ref", &format!("refs/heads/{branch}")])?.is_empty() {
            for subject in git(root, &["log", "--no-merges", "--format=%s", &format!("main..{branch}")])? {
                if !conventional(&subject) {
                    problems.push(format!("commit subject {subject:?} is not `type(scope): subject`"));
                }
            }
        }
    }
    Ok(problems)
}

fn inspect(path: &str, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for (number, line) in text.lines().enumerate() {
        for (needle, reason) in FORBIDDEN_TEXT {
            if line.contains(needle) && (path, needle) != (SYSTEM, "unsafe_code") {
                problems.push(format!("{path}:{}: {needle:?}: {reason}", number + 1));
            }
        }
    }
    problems
}

/// Files without a ledger row, rows without a file, and donors without a pin or a notice.
fn unattributed(root: &Path, ledger: &str) -> Result<Vec<String>, String> {
    let pins = std::fs::read_to_string(root.join("sources.lock.json"));
    let pins = pins.map_err(|e| format!("sources.lock.json: {e}"))?;
    let mut problems = Vec::new();
    let mut recorded = BTreeSet::new();
    for line in ledger.lines().filter(|line| !line.starts_with('#') && !line.is_empty()) {
        let [local, donor, path, license] = line.split('\t').collect::<Vec<_>>()[..] else {
            problems.push(format!("docs/provenance.tsv: {line:?} does not have 4 columns"));
            continue;
        };
        recorded.insert(local.to_owned());
        if !root.join(local).is_file() {
            problems.push(format!("docs/provenance.tsv: {local} does not exist"));
        }
        let pinned = matches!(donor, "original" | "git") || pins.contains(&format!("\"name\": \"{donor}\""));
        if !pinned {
            problems.push(format!("docs/provenance.tsv: {donor} is not pinned in sources.lock.json"));
        }
        if (path == "-") != (donor == "original") {
            problems.push(format!("docs/provenance.tsv: {local}: name the donor path, or use `original` and `-`"));
        }
        match license {
            "GPL-2.0-only" => {}
            "MIT" if root.join(format!("LICENSES/{donor}.txt")).is_file() => {}
            "MIT" => problems.push(format!("LICENSES/{donor}.txt: missing notice for {local}")),
            other => problems.push(format!("docs/provenance.tsv: {other} is not an accepted license")),
        }
    }
    for path in git(root, &["ls-files", "-co", "--exclude-standard", "--", "crates/*.rs"])? {
        if !plan::INDEX_FILES.contains(&path.as_str()) && root.join(&path).exists() && !recorded.contains(&path) {
            problems.push(format!("{path}: no row in docs/provenance.tsv"));
        }
    }
    Ok(problems)
}

/// Upstream reads some `GIT_TEST_*` variables itself; those are behavior, others are cheating.
fn test_variables(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("GIT_TEST_").map(|(at, _)| {
        let name = &text[at..];
        let end = name.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));
        &name[..end.unwrap_or(name.len())]
    })
}

/// Everything that differs from the published `main` this tree started from, committed or not.
pub fn changed_paths(root: &Path) -> Result<BTreeSet<String>, String> {
    let base = git(root, &["merge-base", "HEAD", "origin/main"])?;
    let base = base.first().ok_or("this branch shares no history with main")?;
    let mut paths: BTreeSet<String> = git(root, &["diff", "--name-only", "--no-renames", base])?.into_iter().collect();
    paths.extend(git(root, &["ls-files", "--others", "--exclude-standard"])?);
    Ok(paths)
}

/// The landed commands a change can affect: those built from a changed file, those that need,
/// directly or not, a command whose modules changed, and all of them when shared code did.
pub fn affected_commands(layout: &Layout, tables: &Tables) -> Result<Vec<String>, String> {
    let landed = tables::load_debt(&layout.debt(Profile::Base))?.implemented;
    let changed = changed_paths(&layout.worktree)?;
    let writes = |command: &GitCommand, path: &str| {
        command.modules.iter().flat_map(|module| plan::module_paths(module)).any(|owned| covers(&owned, path))
    };
    let mut commands = BTreeSet::new();
    let mut sources = BTreeSet::new();
    for path in changed.iter().filter(|path| path.starts_with("crates/")) {
        if plan::INDEX_FILES.contains(&path.as_str()) {
            continue;
        }
        let command = tables.commands.keys().find(|name| plan::command_path(name) == *path);
        let owners = tables.commands.iter().filter(|(_, command)| writes(command, path));
        let owners: Vec<&str> = owners.map(|(name, _)| name.as_str()).collect();
        if command.is_none() && owners.is_empty() {
            return Ok(landed.into_iter().collect());
        }
        commands.extend(command.map(String::as_str));
        sources.extend(owners);
    }
    let affected = |name: &String| {
        commands.contains(name.as_str()) || !plan::closure(tables, name).is_disjoint(&sources)
    };
    Ok(landed.iter().filter(|name| affected(name)).cloned().collect())
}

/// An owned path ending in `/` covers everything below it.
fn covers(owned: &str, path: &str) -> bool {
    if owned.ends_with('/') { path.starts_with(owned) } else { path == owned }
}

fn conventional(subject: &str) -> bool {
    const TYPES: [&str; 10] =
        ["feat", "fix", "perf", "refactor", "docs", "test", "build", "ci", "chore", "revert"];
    let Some((kind, text)) = subject.split_once(": ") else { return false };
    let kind = kind.strip_suffix('!').unwrap_or(kind);
    let kind = match kind.split_once('(') {
        Some((kind, scope)) if scope.len() > 1 && scope.ends_with(')') => kind,
        Some(_) => return false,
        None => kind,
    };
    TYPES.contains(&kind)
        && subject.chars().count() <= SUBJECT_LIMIT
        && !text.ends_with('.')
        && text.starts_with(|c: char| !c.is_uppercase() && !c.is_whitespace())
}

/// Every package the workspace's normal, build and dev dependency graphs actually enable. The lock
/// also lists optional dependencies no feature turns on (rustls names ring and aws-lc-rs), so the
/// lock's names alone cannot tell an unused option from a linked crate.
fn active_dependencies(root: &Path) -> Result<BTreeSet<String>, String> {
    let cargo = option_env!("CARGO").unwrap_or("cargo");
    let run = |program: &str| {
        Command::new(program)
            .current_dir(root)
            .args(["tree", "--offline", "--workspace", "--all-features", "-e", "normal,build,dev", "--prefix", "none", "--format", "{p}"])
            .output()
    };
    let output = match run("cargo") {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => run(cargo),
        other => other,
    }
    .map_err(|e| format!("cargo tree: {e}"))?;
    if !output.status.success() {
        return Err(format!("cargo tree: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect())
}

/// Output lines; an exit status of 1 with no output is an empty answer, as from `grep`.
fn git(directory: &Path, arguments: &[&str]) -> Result<Vec<String>, String> {
    let output = Command::new("git").arg("-C").arg(directory).args(arguments).output();
    let output = output.map_err(|e| format!("git: {e}"))?;
    if !output.status.success() && !(output.status.code() == Some(1) && output.stderr.is_empty()) {
        return Err(format!("git {}: {}", arguments.join(" "), String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_knowledge_and_delegation_are_reported_with_their_line() {
        let found = inspect("a.rs", "fn a() {}\nif cwd.contains(\"trash directory\") {}\n");
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("a.rs:2: "));
        assert_eq!(inspect("a.rs", "Command::new(\"git-upload-pack\")").len(), 1);
        assert!(inspect("a.rs", "Command::new(&ssh)").is_empty());
    }

    #[test]
    fn test_variables_are_found_whole() {
        let names: Vec<&str> = test_variables("flag(\"GIT_TEST_A_1\", x) GIT_TEST_B").collect();
        assert_eq!(names, ["GIT_TEST_A_1", "GIT_TEST_B"]);
    }

    #[test]
    fn only_conventional_subjects_pass() {
        assert!(conventional("feat(refs): add symbolic-ref"));
        assert!(conventional("fix!: refuse unknown extensions"));
        assert!(!conventional("Add symbolic-ref"));
        assert!(!conventional("feat(refs): Add symbolic-ref"));
        assert!(!conventional("feat(refs): add symbolic-ref."));
        assert!(!conventional(&format!("feat(refs): {}", "x".repeat(72))));
    }

    #[test]
    fn a_directory_covers_its_contents_and_a_file_only_itself() {
        assert!(covers("a/b/", "a/b/c.rs"));
        assert!(!covers("a/b.rs", "a/b.rs.orig"));
    }
}
