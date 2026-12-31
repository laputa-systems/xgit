//! Choosing and checking out the next commit to test, from upstream `bisect.c` and the
//! next/auto-next paths of `builtin/bisect.c`.

use std::os::unix::ffi::OsStrExt as _;

use crate::bisect::estimate_bisect_steps;
use crate::oid::Oid;
use crate::pathspec::{self, Magic, ParseOptions, Pathspec};
use crate::revwalk::{Revision, Walk};
use crate::{Error, Result};

use super::state::read_bisect_names;
use super::support::{self, Terms};
use super::{Outcome, Run};

struct RefsState {
    bad: Option<Oid>,
    good: Vec<Oid>,
    skipped: Vec<Oid>,
}

fn read_bisect_refs(run: &Run<'_>, terms: &Terms) -> Result<RefsState> {
    let bad_name = support::cat(&[b"refs/bisect/", &terms.bad]);
    let good_prefix = support::cat(&[terms.good.as_slice(), b"-"]);
    let mut state = RefsState { bad: None, good: Vec::new(), skipped: Vec::new() };
    for reference in run.refs.list(b"refs/bisect/")? {
        let Some(name) = reference.name.strip_prefix(b"refs/bisect/".as_slice()) else { continue };
        if reference.name == bad_name {
            state.bad = Some(reference.oid);
        } else if name.starts_with(&good_prefix) {
            state.good.push(reference.oid);
        } else if name.starts_with(b"skip-") {
            state.skipped.push(reference.oid);
        }
    }
    Ok(state)
}

fn hex(oid: &Oid) -> Vec<u8> {
    oid.to_string().into_bytes()
}

fn join_hex(oids: &[Oid]) -> Vec<u8> {
    let mut out = Vec::new();
    for (at, oid) in oids.iter().enumerate() {
        if at > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(&hex(oid));
    }
    out
}

fn make_revision<'a>(
    run: &'a Run<'_>,
) -> Revision<'a> {
    Revision::new(
        run.odb,
        run.repository,
        run.environment,
        run.directory,
        run.refs,
        &run.repository.config,
    )
}

fn error_if_skipped_commits(run: &mut Run<'_>, tried: &[Oid], bad: Option<Oid>, terms: &Terms) -> Result<()> {
    let mut out = support::cat(&[
        b"There are only 'skip'ped commits left to test.\nThe first '",
        &terms.bad,
        b"' commit could be any of:\n",
    ]);
    for oid in tried {
        out.extend_from_slice(&hex(oid));
        out.push(b'\n');
    }
    if let Some(bad) = bad {
        out.extend_from_slice(&hex(&bad));
        out.push(b'\n');
    }
    out.extend_from_slice(b"We cannot bisect more!\n");
    run.write_out(&out)
}

pub(super) fn bisect_checkout(run: &mut Run<'_>, oid: &Oid, no_checkout: bool) -> Result<bool> {
    if let Err(error) = run.update_ref(b"BISECT_EXPECTED_REV", *oid) {
        return Err(Error::Fatal(support::error_text(&error)));
    }
    if no_checkout {
        if let Err(error) = run.update_ref(b"BISECT_HEAD", *oid) {
            return Err(Error::Fatal(support::error_text(&error)));
        }
    } else {
        let args = vec![b"-q".to_vec(), hex(oid), b"--".to_vec()];
        let status = run.driver.checkout(&args, &mut *run.out)?;
        if status != 0 {
            return Ok(false);
        }
    }
    let line = run.commit_line(oid)?;
    run.write_out(&line)?;
    run.write_out(b"\n")?;
    Ok(true)
}

fn show_commit(run: &mut Run<'_>, oid: &Oid) -> Result<()> {
    let status = run.driver.show(oid, &mut *run.out)?;
    if status != 0 {
        return Err(Error::Fatal(support::cat(&[
            b"unable to start 'show' for object '",
            &hex(oid),
            b"'",
        ])));
    }
    Ok(())
}

fn check_ancestors(run: &Run<'_>, bad: Oid, good: &[Oid]) -> Result<bool> {
    let mut revision = make_revision(run);
    let bad_arg = support::cat(&[b"^", &hex(&bad)]);
    if !revision.add_revision_arg(&bad_arg, 0)? {
        return Err(Error::Fatal(b"revision walk setup failed".to_vec()));
    }
    for oid in good {
        let arg = hex(oid);
        if !revision.add_revision_arg(&arg, 0)? {
            return Err(Error::Fatal(b"revision walk setup failed".to_vec()));
        }
    }
    revision.prepare()?;
    Ok(!revision.prepared_commits().is_empty())
}

fn handle_bad_merge_base(
    run: &mut Run<'_>,
    terms: &Terms,
    bad: Oid,
    good: &[Oid],
) -> Result<Outcome> {
    let expected = run.ref_oid(b"BISECT_EXPECTED_REV")?;
    if expected == Some(bad) {
        let bad_hex = hex(&bad);
        let good_hex = join_hex(good);
        let message = if terms.bad == b"bad" && terms.good == b"good" {
            support::cat(&[
                b"The merge base ",
                &bad_hex,
                b" is bad.\nThis means the bug has been fixed between ",
                &bad_hex,
                b" and [",
                &good_hex,
                b"].\n",
            ])
        } else if terms.bad == b"new" && terms.good == b"old" {
            support::cat(&[
                b"The merge base ",
                &bad_hex,
                b" is new.\nThe property has changed between ",
                &bad_hex,
                b" and [",
                &good_hex,
                b"].\n",
            ])
        } else {
            support::cat(&[
                b"The merge base ",
                &bad_hex,
                b" is '",
                &terms.bad,
                b"'.\nThis means the first '",
                &terms.good,
                b"' commit is between ",
                &bad_hex,
                b" and [",
                &good_hex,
                b"].\n",
            ])
        };
        run.write_err(&message)?;
        return Err(Error::Status(3));
    }
    run.write_err(&support::cat(&[
        b"Some '",
        &terms.good,
        b"' revs are not ancestors of the '",
        &terms.bad,
        b"' rev.\ngit bisect cannot work properly in this case.\nMaybe you mistook '",
        &terms.good,
        b"' and '",
        &terms.bad,
        b"' revs?\n",
    ]))?;
    Err(Error::Status(1))
}

fn check_merge_bases(
    run: &mut Run<'_>,
    terms: &Terms,
    state: &RefsState,
    bad: Oid,
    no_checkout: bool,
) -> Result<Outcome> {
    let mut walk = Walk::new(run.odb, run.repository, run.environment, run.directory);
    let bases = walk.merge_bases_many(bad, &state.good)?;
    for mb in bases {
        if mb == bad {
            return handle_bad_merge_base(run, terms, bad, &state.good);
        } else if state.good.contains(&mb) {
            continue;
        } else if state.skipped.contains(&mb) {
            run.write_err(&support::cat(&[
                b"warning: the merge base between ",
                &hex(&bad),
                b" and [",
                &join_hex(&state.good),
                b"] must be skipped.\nSo we cannot be sure the first '",
                &terms.bad,
                b"' commit is between ",
                &hex(&mb),
                b" and ",
                &hex(&bad),
                b".\nWe continue anyway.\n",
            ]))?;
        } else {
            run.write_out(b"Bisecting: a merge base must be tested\n")?;
            if !bisect_checkout(run, &mb, no_checkout)? {
                return Ok(Outcome::Failed);
            }
            return Ok(Outcome::MergeBaseTested);
        }
    }
    Ok(Outcome::Ok)
}

fn check_good_are_ancestors_of_bad(
    run: &mut Run<'_>,
    terms: &Terms,
    state: &RefsState,
    no_checkout: bool,
) -> Result<Outcome> {
    let Some(bad) = state.bad else {
        return Err(support::failed(support::cat(&[b"a '", &terms.bad, b"' revision is needed"])));
    };
    let ancestors_ok = run.path("BISECT_ANCESTORS_OK");
    if std::fs::metadata(&ancestors_ok).is_ok_and(|meta| meta.is_file()) {
        return Ok(Outcome::Ok);
    }
    if state.good.is_empty() {
        return Ok(Outcome::Ok);
    }
    let result = if check_ancestors(run, bad, &state.good)? {
        check_merge_bases(run, terms, state, bad, no_checkout)?
    } else {
        Outcome::Ok
    };
    if result != Outcome::Ok {
        return Ok(result);
    }
    if let Err(error) = support::write_file(&ancestors_ok, b"") {
        run.write_err(&support::cat(&[
            b"warning: could not create file '",
            ancestors_ok.as_os_str().as_bytes(),
            b"': ",
            &support::error_text(&error),
            b"\n",
        ]))?;
    }
    Ok(Outcome::Ok)
}

fn get_prn(count: u32) -> u32 {
    let value = count.wrapping_mul(1103515245).wrapping_add(12345);
    (value / 65536) % 32768
}

fn sqrti(value: i32) -> i32 {
    if value == 0 {
        return 0;
    }
    let val = value as f32;
    let mut x = val;
    loop {
        let y = (x + val / x) / 2.0;
        let d = if y > x { y - x } else { x - y };
        x = y;
        if d < 0.5 {
            break;
        }
    }
    x as i32
}

fn skip_away(list: Vec<Oid>, count: usize, bad: Option<Oid>) -> Vec<Oid> {
    if list.is_empty() {
        return list;
    }
    let prn = get_prn(count as u32) as i64;
    let index = (((count as i64 * prn) / 32768) * i64::from(sqrti(prn as i32))
        / i64::from(sqrti(32768))) as usize;
    let mut result = 0usize;
    for (at, oid) in list.iter().enumerate() {
        if at == index {
            if Some(*oid) != bad {
                result = at;
            } else if at > 0 {
                result = at - 1;
            } else {
                result = 0;
            }
            break;
        }
    }
    list[result..].to_vec()
}

fn filter_skipped(
    list: &[Oid],
    skipped: &[Oid],
    tried: &mut Vec<Oid>,
    skipped_first: &mut bool,
) -> Vec<Oid> {
    tried.clear();
    *skipped_first = false;
    if skipped.is_empty() {
        return list.to_vec();
    }
    let mut filtered = Vec::new();
    for &oid in list {
        if skipped.contains(&oid) {
            if !*skipped_first {
                *skipped_first = true;
            }
            tried.push(oid);
        } else if !*skipped_first {
            return vec![oid];
        } else {
            filtered.push(oid);
        }
    }
    filtered
}

struct BisectionInputs {
    bad: Option<Oid>,
    good: Vec<Oid>,
    skipped: Vec<Oid>,
    no_checkout: bool,
    first_parent: bool,
}

fn inputs(run: &Run<'_>, terms: &Terms) -> Result<BisectionInputs> {
    let state = read_bisect_refs(run, terms)?;
    let no_checkout = run.ref_exists(b"BISECT_HEAD")?;
    let first_parent = run.path("BISECT_FIRST_PARENT").exists();
    Ok(BisectionInputs {
        bad: state.bad,
        good: state.good,
        skipped: state.skipped,
        no_checkout,
        first_parent,
    })
}

fn parse_paths(run: &Run<'_>, paths: &[Vec<u8>]) -> Result<Option<Pathspec>> {
    if paths.is_empty() {
        return Ok(None);
    }
    let globals = pathspec::Global::from_environment(run.environment)?;
    let prefix = run.repository.prefix(run.directory);
    let parse_options = ParseOptions {
        flags: pathspec::ParseFlags::default(),
        globals,
        prefix: prefix.as_ref().map(|prefix| prefix.as_bytes()),
        work_tree: run.repository.work_tree.as_deref(),
        git_dir: Some(run.repository.git_dir.as_path()),
    };
    let refs: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    Ok(Some(Pathspec::parse(&parse_options, Magic::NONE, &refs)?))
}

fn add_walk_arguments(
    revision: &mut Revision<'_>,
    bad: Oid,
    good: &[Oid],
    pathspec: Option<Pathspec>,
) -> Result<()> {
    let bad_arg = hex(&bad);
    if !revision.add_revision_arg(&bad_arg, 0)? {
        return Err(Error::Fatal(b"revision walk setup failed".to_vec()));
    }
    for oid in good {
        let arg = support::cat(&[b"^", &hex(oid)]);
        if !revision.add_revision_arg(&arg, 0)? {
            return Err(Error::Fatal(b"revision walk setup failed".to_vec()));
        }
    }
    if let Some(pathspec) = pathspec {
        revision.options_mut().prune = !pathspec.items.is_empty();
        revision.set_prune_data(pathspec);
    }
    Ok(())
}

fn bisect_skipped_commits(run: &mut Run<'_>, terms: &Terms) -> Result<()> {
    let state = read_bisect_refs(run, terms)?;
    let Some(bad) = state.bad else { return Ok(()) };
    let mut revision = make_revision(run);
    add_walk_arguments(&mut revision, bad, &state.good, None)?;
    revision.prepare()?;
    let mut entry = b"# only skipped commits left to test\n".to_vec();
    while let Some(commit) = revision.next_commit()? {
        let line = run.commit_line(&commit.oid)?;
        entry.extend_from_slice(&support::cat(&[
            b"# possible first '",
            &terms.bad,
            b"' commit: ",
            &line,
            b"\n",
        ]));
    }
    drop(revision);
    run.append_log(&entry)
}

fn bisect_successful(run: &mut Run<'_>, terms: &Terms) -> Result<()> {
    let bad_ref = support::cat(&[b"refs/bisect/", &terms.bad]);
    let Some(oid) = run.ref_oid(&bad_ref)? else {
        return Err(support::failed(support::cat(&[
            b"could not find commit for '",
            &bad_ref,
            b"'",
        ])));
    };
    let Some(commit) = run.resolve_commit(&hex(&oid))? else {
        return Err(support::failed(support::cat(&[
            b"could not find commit for '",
            &bad_ref,
            b"'",
        ])));
    };
    let line = run.commit_line(&commit)?;
    run.append_log(&support::cat(&[
        b"# first '",
        &terms.bad,
        b"' commit: ",
        &line,
        b"\n",
    ]))
}

fn next_all(run: &mut Run<'_>) -> Result<Outcome> {
    let terms = support::read_bisect_terms(run)?;
    let some_inputs = inputs(run, &terms)?;
    let early = check_good_are_ancestors_of_bad(run, &terms, &RefsState {
        bad: some_inputs.bad,
        good: some_inputs.good.clone(),
        skipped: some_inputs.skipped.clone(),
    }, some_inputs.no_checkout)?;
    if early != Outcome::Ok {
        return Ok(early);
    }
    let Some(bad) = some_inputs.bad else {
        return Err(support::failed(support::cat(&[b"a '", &terms.bad, b"' revision is needed"])));
    };
    let paths = read_bisect_names(run)?;
    let pathspec = parse_paths(run, &paths)?;
    let mut revision = make_revision(run);
    add_walk_arguments(&mut revision, bad, &some_inputs.good, pathspec)?;
    revision.options_mut().first_parent_only = some_inputs.first_parent;
    revision.options_mut().limited = true;
    revision.prepare()?;
    let find_all = !some_inputs.skipped.is_empty();
    let outcome = revision.find_bisection(find_all, some_inputs.first_parent)?;
    drop(revision);
    let reaches = outcome.reaches;
    let all = outcome.all;
    let mut list: Vec<Oid> = outcome.entries.iter().map(|entry| entry.oid).collect();
    let mut tried = Vec::new();
    if !some_inputs.skipped.is_empty() {
        let mut skipped_first = false;
        let filtered = filter_skipped(&list, &some_inputs.skipped, &mut tried, &mut skipped_first);
        list = if skipped_first {
            let count = filtered.len();
            skip_away(filtered, count, some_inputs.bad)
        } else {
            filtered
        };
    }
    let Some(bisect_rev) = list.first().copied() else {
        if !tried.is_empty() {
            error_if_skipped_commits(run, &tried, None, &terms)?;
            return Ok(Outcome::OnlySkippedLeft);
        }
        let Some(bad_oid) = some_inputs.bad else {
            return Err(support::failed(support::cat(&[b"a '", &terms.bad, b"' revision is needed"])));
        };
        run.write_out(&support::cat(&[
            &hex(&bad_oid),
            b" was both '",
            &terms.good,
            b"' and '",
            &terms.bad,
            b"'\n",
        ]))?;
        return Err(Error::Status(1));
    };
    if all == 0 {
        run.write_err(b"No testable commit found.\nMaybe you started with bad path arguments?\n")?;
        return Err(Error::Status(4));
    }
    if some_inputs.bad == Some(bisect_rev) {
        if !tried.is_empty() {
            error_if_skipped_commits(run, &tried, Some(bisect_rev), &terms)?;
            return Ok(Outcome::OnlySkippedLeft);
        }
        run.write_out(&support::cat(&[
            &hex(&bisect_rev),
            b" is the first '",
            &terms.bad,
            b"' commit\n",
        ]))?;
        show_commit(run, &bisect_rev)?;
        return Ok(Outcome::FirstBadFound);
    }
    let nr = all - reaches - 1;
    let steps = estimate_bisect_steps(all);
    let steps_msg = if steps == 1 {
        format!("(roughly {steps} step)")
    } else {
        format!("(roughly {steps} steps)")
    };
    let line = if nr == 1 {
        format!("Bisecting: {nr} revision left to test after this {steps_msg}\n")
    } else {
        format!("Bisecting: {nr} revisions left to test after this {steps_msg}\n")
    };
    run.write_out(line.as_bytes())?;
    if !bisect_checkout(run, &bisect_rev, some_inputs.no_checkout)? {
        return Ok(Outcome::Failed);
    }
    Ok(Outcome::Ok)
}

fn bisect_next(run: &mut Run<'_>, terms: &Terms) -> Result<Outcome> {
    if !support::autostart(run)? {
        return Err(Error::Status(1));
    }
    let current = terms.good.clone();
    if !support::next_check(run, terms, Some(&current))? {
        return Err(Error::Status(1));
    }
    let res = next_all(run)?;
    match res {
        Outcome::FirstBadFound => {
            bisect_successful(run, terms)?;
            Ok(Outcome::FirstBadFound)
        }
        Outcome::OnlySkippedLeft => {
            bisect_skipped_commits(run, terms)?;
            Ok(Outcome::OnlySkippedLeft)
        }
        other => Ok(other),
    }
}

pub fn auto_next(run: &mut Run<'_>, terms: &Terms) -> Result<Outcome> {
    if !support::next_check(run, terms, None)? {
        support::bisect_print_status(run, terms)?;
        return Ok(Outcome::Ok);
    }
    bisect_next(run, terms)
}

pub fn next_command(run: &mut Run<'_>) -> Result<Outcome> {
    let mut terms = Terms::default_bad_good();
    if !support::load_terms(run, &mut terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    bisect_next(run, &terms)
}

