//! `git bisect run`: test each revision with a shell command, from upstream
//! `builtin/bisect.c`.

use crate::oid::Oid;
use crate::{Error, Result};

use super::state::shell_quote_argv;
use super::support::{self, ResetMode, Terms};
use super::{next, Outcome, Run};

fn do_bisect_run(run: &mut Run<'_>, command: &[u8]) -> Result<i32> {
    run.write_out(&support::cat(&[b"running ", command, b"\n"]))?;
    run.flush_out()?;
    run.driver.shell(command)
}

fn first_good(run: &Run<'_>, terms: &Terms) -> Result<Option<Oid>> {
    let prefix = support::cat(&[terms.good.as_slice(), b"-"]);
    for reference in run.refs.list(b"refs/bisect/")? {
        let Some(name) = reference.name.strip_prefix(b"refs/bisect/".as_slice()) else { continue };
        if name.starts_with(&prefix) {
            return Ok(Some(reference.oid));
        }
    }
    Ok(None)
}

fn verify_good(run: &mut Run<'_>, terms: &Terms, command: &[u8]) -> Result<i32> {
    let Some(good_rev) = first_good(run, terms)? else { return Ok(-1) };
    let no_checkout = run.ref_exists(b"BISECT_HEAD")?;
    let current_name = if no_checkout { b"BISECT_HEAD".as_slice() } else { b"HEAD".as_slice() };
    let Some(current_rev) = run.ref_oid(current_name)? else { return Ok(-1) };
    if !next::bisect_checkout(&mut *run, &good_rev, no_checkout)? {
        return Ok(-1);
    }
    let rc = do_bisect_run(run, command)?;
    if !next::bisect_checkout(&mut *run, &current_rev, no_checkout)? {
        return Ok(-1);
    }
    Ok(rc)
}

pub fn run_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    if args.is_empty() {
        return Err(support::failed(b"'git bisect run' failed: no command provided.".to_vec()));
    }
    let mut terms = Terms::default_bad_good();
    if !support::load_terms(run, &mut terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    bisect_run(run, &mut terms, args)
}

fn bisect_run(run: &mut Run<'_>, terms: &mut Terms, args: &[Vec<u8>]) -> Result<Outcome> {
    if !support::next_check(run, terms, None)? {
        return Ok(Outcome::Failed);
    }
    let mut index = 0usize;
    let mut reset: Option<ResetMode> = None;
    if args[0] == b"--reset-when-found" {
        reset = Some(ResetMode::Original);
        index = 1;
    } else if let Some(value) = args[0].strip_prefix(b"--reset-when-found=") {
        reset = Some(support::parse_reset_when_found(value)?);
        index = 1;
    }
    if reset.is_some() && run.ref_exists(b"BISECT_HEAD")? {
        return Err(support::failed(
            b"options '--reset-when-found' and '--no-checkout' cannot be used together".to_vec(),
        ));
    }
    if let Some(mode) = reset {
        let name = match mode {
            ResetMode::Original => b"original".as_slice(),
            ResetMode::Found => b"found".as_slice(),
        };
        support::write_file(&run.path("BISECT_RESET_WHEN_FOUND"), &support::cat(&[name, b"\n"]))?;
    }
    let command_args = &args[index..];
    if command_args.is_empty() {
        return Err(support::failed(b"bisect run failed: no command provided.".to_vec()));
    }
    let quoted = shell_quote_argv(command_args);
    let command = support::trim(&quoted).to_vec();
    let mut is_first_run = true;
    loop {
        let res = do_bisect_run(run, &command)?;
        if is_first_run && (res == 126 || res == 127) {
            let rc = verify_good(run, terms, &command)?;
            is_first_run = false;
            if rc < 0 || rc >= 128 {
                return Err(support::failed(support::cat(&[
                    b"unable to verify ",
                    &command,
                    b" on '",
                    &terms.good,
                    b"' revision",
                ])));
            }
            if rc == res {
                return Err(support::failed(support::cat(&[
                    b"bogus exit code ",
                    rc.to_string().as_bytes(),
                    b" for '",
                    &terms.good,
                    b"' revision",
                ])));
            }
        }
        if res < 0 || res >= 128 {
            let message = support::cat(&[
                b"bisect run failed: exit code ",
                res.to_string().as_bytes(),
                b" from ",
                &command,
                b" is < 0 or >= 128",
            ]);
            let status = (0i32.wrapping_sub(res)) as u8;
            return Err(Error::Failed { message, status });
        }
        let new_state: Vec<u8> = if res == 125 {
            b"skip".to_vec()
        } else if res == 0 {
            terms.good.clone()
        } else {
            terms.bad.clone()
        };
        let mut captured = Vec::new();
        let step = {
            let repository = run.repository;
            let environment = run.environment;
            let directory = run.directory;
            let refs = run.refs;
            let odb = run.odb;
            let err = &mut *run.err;
            let driver = &mut *run.driver;
            let mut child = Run {
                repository,
                environment,
                directory,
                refs,
                odb,
                out: &mut captured,
                err,
                driver,
            };
            let state_args = vec![new_state.clone()];
            let result = super::state::bisect_state(&mut child, terms, &state_args);
            support::catch_step(&mut child, result)
        }?;
        support::write_file(&run.path("BISECT_RUN"), &captured)?;
        run.write_out(&captured)?;
        match step {
            Outcome::OnlySkippedLeft => {
                return Err(Error::Failed {
                    message: b"bisect run cannot continue any more".to_vec(),
                    status: 2,
                });
            }
            Outcome::MergeBaseTested => {
                run.write_out(b"bisect run success\n")?;
                return Ok(Outcome::Ok);
            }
            Outcome::FirstBadFound => {
                run.write_out(&support::cat(&[
                    b"bisect found first '",
                    &terms.bad,
                    b"' commit\n",
                ]))?;
                return Ok(Outcome::FirstBadFound);
            }
            Outcome::Ok => continue,
            other => {
                let code = other.code();
                return Err(Error::Failed {
                    message: support::cat(&[
                        b"bisect run failed: 'git bisect ",
                        &new_state,
                        b"' exited with error code ",
                        code.to_string().as_bytes(),
                    ]),
                    status: (0i32.wrapping_sub(code)) as u8,
                });
            }
        }
    }
}
