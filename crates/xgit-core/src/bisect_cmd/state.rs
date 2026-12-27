//! `git bisect start`, state commands, skip, log, terms, replay and visualize, from
//! upstream `builtin/bisect.c`.

use std::os::unix::ffi::OsStrExt as _;

use crate::oid::Oid;
use crate::quote;
use crate::refs::{Resolution, Target};
use crate::revwalk::Revision;
use crate::{Error, Result};

use super::support::{self, Lookup, ResetMode, Terms};
use super::{Outcome, Run};

pub(super) fn shell_quote_argv(args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for arg in args {
        out.push(b' ');
        quote::shell(arg, &mut out);
    }
    out
}

fn push_word(out: &mut Vec<Vec<u8>>, word: &[u8]) {
    out.push(word.to_vec());
}

fn split_words(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        while let [first, tail @ ..] = rest {
            if *first == b' ' || *first == b'\t' {
                rest = tail;
            } else {
                break;
            }
        }
        if rest.is_empty() {
            break;
        }
        if rest[0] == b'\'' {
            if let Some((word, tail)) = quote::shell_unquote(rest) {
                push_word(&mut out, &word);
                rest = tail;
            } else {
                push_word(&mut out, rest);
                break;
            }
        } else {
            let end = rest
                .iter()
                .position(|&byte| byte == b' ' || byte == b'\t')
                .unwrap_or(rest.len());
            push_word(&mut out, &rest[..end]);
            rest = &rest[end..];
        }
    }
    out
}

pub fn read_bisect_names(run: &Run<'_>) -> Result<Vec<Vec<u8>>> {
    let path = run.path("BISECT_NAMES");
    let Some(data) = support::read_optional(&path)? else { return Ok(Vec::new()) };
    let bad_quote = |line: &[u8]| {
        Error::Fatal(format!(
            "Badly quoted content in file '{}': {}",
            path.display(),
            String::from_utf8_lossy(line)
        ).into_bytes())
    };
    let mut words = Vec::new();
    for line in support::lines(&data) {
        let mut rest = support::trim(line);
        if rest.is_empty() {
            continue;
        }
        let original = rest;
        while !rest.is_empty() {
            if rest[0] != b'\'' {
                return Err(bad_quote(original));
            }
            let Some((word, tail)) = quote::shell_unquote(rest) else {
                return Err(bad_quote(original));
            };
            words.push(word);
            if tail.is_empty() {
                rest = tail;
                break;
            }
            if tail[0] != b' ' && tail[0] != b'\t' {
                return Err(bad_quote(original));
            }
            rest = support::trim_start(tail);
            if rest.is_empty() {
                return Err(bad_quote(original));
            }
        }
    }
    Ok(words)
}

pub fn bisect_write(
    run: &mut Run<'_>,
    terms: &Terms,
    state: &[u8],
    rev: &[u8],
    nolog: bool,
) -> Result<()> {
    let tag = if state == terms.bad {
        support::cat(&[b"refs/bisect/", state])
    } else if state == terms.good || state == b"skip" {
        support::cat(&[b"refs/bisect/", state, b"-", rev])
    } else {
        return Err(support::failed(support::cat(&[b"Bad bisect_write argument: ", state])));
    };
    let Some(oid) = run.resolve_oid(rev)? else {
        return Err(support::failed(support::cat(&[b"couldn't get the oid of the rev '", rev, b"'"])));
    };
    if let Err(error) = run.update_ref(&tag, oid) {
        return Err(support::failed(support::error_text(&error)));
    }
    let subject = run.commit_subject(&oid)?;
    let mut entry = support::cat(&[
        b"# ",
        state,
        b": [",
        oid.to_string().as_bytes(),
        b"] ",
        &subject,
        b"\n",
    ]);
    if !nolog {
        entry.extend_from_slice(&support::cat(&[b"git bisect ", state, b" ", rev, b"\n"]));
    }
    run.append_log(&entry)
}

fn head_start(run: &Run<'_>) -> Result<Vec<u8>> {
    match run.refs.read(b"HEAD")? {
        Some(Target::Symbolic(target)) => match run.refs.resolve(&target)? {
            Resolution::Found { name, oid } => {
                if let Some(short) = name.strip_prefix(b"refs/heads/".as_slice()) {
                    Ok(short.to_vec())
                } else {
                    Ok(oid.to_string().into_bytes())
                }
            }
            _ => {
                if let Some(short) = target.strip_prefix(b"refs/heads/".as_slice()) {
                    Ok(short.to_vec())
                } else {
                    Err(support::failed(b"bad HEAD - strange symbolic ref".to_vec()))
                }
            }
        },
        Some(Target::Oid(oid)) => Ok(oid.to_string().into_bytes()),
        Some(Target::Broken) => {
            match run.resolve_oid(b"HEAD")? {
                Some(oid) => Ok(oid.to_string().into_bytes()),
                None => Err(support::failed(b"bad HEAD - I need a HEAD".to_vec())),
            }
        }
        None => Err(support::failed(b"bad HEAD - I need a HEAD".to_vec())),
    }
}

pub fn start_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    let mut terms = Terms::default_bad_good();
    let mut no_checkout = run.repository.is_bare();
    let mut first_parent_only = false;
    let mut reset_when_found: Option<ResetMode> = None;
    let mut must_write_terms = false;
    let mut revs: Vec<Vec<u8>> = Vec::new();
    let has_double_dash = args.iter().any(|arg| arg == b"--");
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == b"--" {
            break;
        } else if arg == b"--no-checkout" {
            no_checkout = true;
        } else if arg == b"--first-parent" {
            first_parent_only = true;
        } else if arg == b"--reset-when-found" {
            reset_when_found = Some(ResetMode::Original);
        } else if let Some(value) = arg.strip_prefix(b"--reset-when-found=") {
            reset_when_found = Some(support::parse_reset_when_found(value)?);
        } else if arg == b"--term-good" || arg == b"--term-old" {
            i += 1;
            let Some(value) = args.get(i) else {
                return Err(support::failed(b"'' is not a valid term".to_vec()));
            };
            must_write_terms = true;
            terms.good = value.clone();
        } else if let Some(value) = arg
            .strip_prefix(b"--term-good=")
            .or_else(|| arg.strip_prefix(b"--term-old="))
        {
            must_write_terms = true;
            terms.good = value.to_vec();
        } else if arg == b"--term-bad" || arg == b"--term-new" {
            i += 1;
            let Some(value) = args.get(i) else {
                return Err(support::failed(b"'' is not a valid term".to_vec()));
            };
            must_write_terms = true;
            terms.bad = value.clone();
        } else if let Some(value) = arg
            .strip_prefix(b"--term-bad=")
            .or_else(|| arg.strip_prefix(b"--term-new="))
        {
            must_write_terms = true;
            terms.bad = value.to_vec();
        } else if arg.starts_with(b"--") {
            return Err(support::failed(support::cat(&[b"unrecognized option: '", arg, b"'"])));
        } else if let Some(oid) = run.resolve_commit(arg)? {
            revs.push(oid.to_string().into_bytes());
        } else if has_double_dash {
            return Err(Error::Fatal(support::cat(&[
                b"'",
                arg,
                b"' does not appear to be a valid revision",
            ])));
        } else {
            break;
        }
        i += 1;
    }
    if reset_when_found.is_some() && no_checkout {
        return Err(support::failed(
            b"options '--reset-when-found' and '--no-checkout' cannot be used together".to_vec(),
        ));
    }
    let pathspec_pos = i;
    if !revs.is_empty() {
        must_write_terms = true;
    }
    let mut states: Vec<Vec<u8>> = Vec::new();
    for at in 0..revs.len() {
        if at == 0 {
            states.push(terms.bad.clone());
        } else {
            states.push(terms.good.clone());
        }
    }
    let start_head: Vec<u8> = if !support::is_empty_or_missing(&run.path("BISECT_START")) {
        let data = support::read_optional(&run.path("BISECT_START"))?.unwrap_or_default();
        let start = support::trim(&data).to_vec();
        if !no_checkout {
            let status = run
                .driver
                .checkout(&[start.clone(), b"--".to_vec()], &mut *run.out)?;
            if status != 0 {
                return Err(support::failed(support::cat(&[
                    b"checking out '",
                    &start,
                    b"' failed. Try 'git bisect start <valid-branch>'.",
                ])));
            }
        }
        start
    } else {
        head_start(run)?
    };
    support::clean_state(run)?;
    support::write_file(&run.path("BISECT_START"), &support::cat(&[&start_head, b"\n"]))?;
    if first_parent_only {
        support::write_file(&run.path("BISECT_FIRST_PARENT"), b"\n")?;
    }
    if let Some(mode) = reset_when_found {
        let name = match mode {
            ResetMode::Original => b"original".as_slice(),
            ResetMode::Found => b"found".as_slice(),
        };
        support::write_file(&run.path("BISECT_RESET_WHEN_FOUND"), &support::cat(&[name, b"\n"]))?;
    }
    if no_checkout {
        let Some(oid) = run.resolve_oid(&start_head)? else {
            return Err(support::failed(support::cat(&[b"invalid ref: '", &start_head, b"'"])));
        };
        run.update_ref(b"BISECT_HEAD", oid)?;
    }
    let names = if pathspec_pos + 1 < args.len() {
        shell_quote_argv(&args[pathspec_pos..])
    } else {
        Vec::new()
    };
    support::write_file(&run.path("BISECT_NAMES"), &support::cat(&[&names, b"\n"]))?;
    for (state, rev) in states.iter().zip(revs.iter()) {
        bisect_write(run, &terms, state, rev, true)?;
    }
    if must_write_terms {
        support::write_terms(run, &terms.bad, &terms.good)?;
    }
    let mut log_entry = b"git bisect start".to_vec();
    log_entry.extend_from_slice(&shell_quote_argv(args));
    log_entry.push(b'\n');
    run.append_log(&log_entry)?;
    let result = super::next::auto_next(run, &terms);
    match result {
        Ok(outcome) => {
            if !outcome.is_success() {
                support::clean_state(run)?;
            }
            Ok(outcome)
        }
        Err(error @ (Error::Failed { .. } | Error::Status(_))) => {
            let _ = support::clean_state(run);
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub fn state_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    let mut terms = Terms::default_bad_good();
    if !support::load_terms(run, &mut terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    if !support::check_and_set_terms(run, &mut terms, &args[0])?
        || !support::one_of(&args[0], &[&terms.good, &terms.bad])
    {
        return Err(support::usage_unknown(&args[0]));
    }
    bisect_state(run, &mut terms, args)
}

pub fn bisect_state(run: &mut Run<'_>, terms: &mut Terms, args: &[Vec<u8>]) -> Result<Outcome> {
    if args.is_empty() {
        return Err(support::failed(b"Please call `--bisect-state` with at least one argument".to_vec()));
    }
    if !support::autostart(run)? {
        return Err(Error::Status(1));
    }
    let state = args[0].clone();
    support::check_and_set_terms(run, terms, &state)?;
    if !support::one_of(&state, &[&terms.good, &terms.bad, b"skip"]) {
        return Err(Error::Status(1));
    }
    let rest = &args[1..];
    if rest.len() > 1 && state == terms.bad {
        return Err(support::failed(support::cat(&[
            b"'git bisect ",
            &terms.bad,
            b"' can take only one argument.",
        ])));
    }
    let mut oids: Vec<Oid> = Vec::new();
    if rest.is_empty() {
        let mut head = b"BISECT_HEAD".as_slice();
        let mut found = run.resolve_commit(head)?;
        if found.is_none() {
            head = b"HEAD";
            found = run.resolve_commit(head)?;
        }
        let Some(oid) = found else {
            return Err(support::failed(support::cat(&[b"Bad rev input: ", head])));
        };
        oids.push(oid);
    } else {
        for arg in rest {
            match run.lookup(arg)? {
                Lookup::Commit(oid) => oids.push(oid),
                Lookup::Missing => {
                    return Err(support::failed(support::cat(&[b"Bad rev input: ", arg])));
                }
                Lookup::NotCommit => {
                    return Err(Error::Fatal(support::cat(&[b"Bad rev input (not a commit): ", arg])));
                }
            }
        }
    }
    let expected = run.ref_oid(b"BISECT_EXPECTED_REV")?;
    let mut verify_expected = expected.is_some();
    let expected_oid = expected.unwrap_or_else(|| Oid::null(run.odb.hash()));
    for oid in oids {
        bisect_write(run, terms, &state, oid.to_string().as_bytes(), false)?;
        if verify_expected && oid != expected_oid {
            support::unlink_quiet(&run.path("BISECT_ANCESTORS_OK"));
            if run.ref_oid(b"BISECT_EXPECTED_REV")?.is_some() {
                let _ = run.delete_ref(b"BISECT_EXPECTED_REV");
            }
            verify_expected = false;
        }
    }
    super::next::auto_next(run, terms)
}

fn expand_skip_arg(run: &mut Run<'_>, arg: &[u8]) -> Result<Vec<Vec<u8>>> {
    if !arg.windows(2).any(|pair| pair == b"..") {
        return Ok(vec![arg.to_vec()]);
    }
    let config = &run.repository.config;
    let mut revision =
        Revision::new(run.odb, run.repository, run.environment, run.directory, run.refs, config);
    if !revision.add_revision_arg(arg, 0)? {
        return Err(Error::Fatal(support::cat(&[b"bad revision '", arg, b"'"])));
    }
    revision.prepare()?;
    let mut out = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        out.push(commit.oid.to_string().into_bytes());
    }
    Ok(out)
}

pub fn skip_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    let mut terms = Terms::default_bad_good();
    if !support::load_terms(run, &mut terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    let mut argv_state: Vec<Vec<u8>> = vec![b"skip".to_vec()];
    for arg in args {
        argv_state.extend(expand_skip_arg(run, arg)?);
    }
    bisect_state(run, &mut terms, &argv_state)
}

pub fn reset_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    if args.len() > 1 {
        return Err(support::failed(
            b"'git bisect reset' requires either no argument or a commit".to_vec(),
        ));
    }
    support::bisect_reset(run, args.first().map(Vec::as_slice), false)?;
    support::clean_state(run)?;
    Ok(Outcome::Ok)
}

pub fn log_command(run: &mut Run<'_>) -> Result<Outcome> {
    let path = run.path("BISECT_LOG");
    if support::is_empty_or_missing(&path) {
        return Err(support::failed(b"We are not bisecting.".to_vec()));
    }
    let data = std::fs::read(&path).map_err(|error| Error::io("cannot open file", &path, &error))?;
    run.write_out(&data)?;
    Ok(Outcome::Ok)
}

fn print_terms(run: &mut Run<'_>, terms: &Terms, option: Option<&[u8]>) -> Result<()> {
    match option {
        None => run.write_out(&support::cat(&[
            b"Your current terms are '",
            &terms.good,
            b"' for the old state\nand '",
            &terms.bad,
            b"' for the new state.\n",
        ])),
        Some(option) if support::one_of(option, &[b"--term-good", b"--term-old"]) => {
            run.write_out(&support::cat(&[&terms.good, b"\n"]))
        }
        Some(option) if support::one_of(option, &[b"--term-bad", b"--term-new"]) => {
            run.write_out(&support::cat(&[&terms.bad, b"\n"]))
        }
        Some(option) => Err(support::failed(support::cat(&[
            b"invalid argument ",
            option,
            b" for 'git bisect terms'.\nSupported options are: --term-good|--term-old and --term-bad|--term-new.",
        ]))),
    }
}

fn bisect_terms_command(run: &mut Run<'_>, terms: &mut Terms, option: Option<&[u8]>) -> Result<()> {
    if !support::load_terms(run, terms, false)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    print_terms(run, terms, option)
}

pub fn terms_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    if args.len() > 1 {
        return Err(support::failed(b"'git bisect terms' requires 0 or 1 argument".to_vec()));
    }
    let mut terms = Terms::default_bad_good();
    bisect_terms_command(run, &mut terms, args.first().map(Vec::as_slice))?;
    Ok(Outcome::Ok)
}

fn process_replay_line(run: &mut Run<'_>, terms: &mut Terms, line: &[u8]) -> Result<()> {
    let mut p = line;
    while let [first, tail @ ..] = p {
        if *first == b' ' || *first == b'\t' {
            p = tail;
        } else {
            break;
        }
    }
    let rest = if let Some(rest) = p.strip_prefix(b"git bisect".as_slice()) {
        rest
    } else if let Some(rest) = p.strip_prefix(b"git-bisect".as_slice()) {
        rest
    } else {
        return Ok(());
    };
    if rest.first().is_none_or(|byte| !byte.is_ascii_whitespace()) {
        return Ok(());
    }
    let mut p = rest;
    while let [first, tail @ ..] = p {
        if *first == b' ' || *first == b'\t' {
            p = tail;
        } else {
            break;
        }
    }
    let end = p
        .iter()
        .position(|&byte| byte == b' ' || byte == b'\t')
        .unwrap_or(p.len());
    let word = &p[..end];
    let mut tail = &p[end..];
    while let [first, rest @ ..] = tail {
        if *first == b' ' || *first == b'\t' {
            tail = rest;
        } else {
            break;
        }
    }
    if !support::load_terms(run, terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    support::check_and_set_terms(run, terms, word)?;
    if word == b"start" {
        let argv = split_words(tail);
        let outcome = start_command(run, &argv)?;
        if outcome != Outcome::Ok {
            return Err(Error::Status(1));
        }
        return Ok(());
    }
    if support::one_of(word, &[&terms.good, &terms.bad, b"skip"]) {
        return bisect_write(run, terms, word, tail, false);
    }
    if word == b"terms" {
        let argv = split_words(tail);
        let option = if argv.len() == 1 { Some(argv[0].as_slice()) } else { None };
        return bisect_terms_command(run, terms, option);
    }
    Err(support::failed(support::cat(&[b"'", word, b"'?? what are you talking about?"])))
}

pub fn replay_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    if args.len() != 1 {
        return Err(support::failed(b"no logfile given".to_vec()));
    }
    let filename = &args[0];
    if support::is_empty_or_missing(std::path::Path::new(std::ffi::OsStr::from_bytes(filename))) {
        return Err(support::failed(support::cat(&[b"cannot read file '", filename, b"' for replaying"])));
    }
    let data = std::fs::read(std::path::Path::new(std::ffi::OsStr::from_bytes(filename)))
        .map_err(|error| Error::io("cannot read file", std::path::Path::new(std::ffi::OsStr::from_bytes(filename)), &error))?;
    support::clean_state(run)?;
    let mut terms = Terms::default_bad_good();
    for raw in support::lines(&data) {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        process_replay_line(run, &mut terms, line)?;
    }
    super::next::auto_next(run, &terms)
}

pub fn visualize_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    let mut terms = Terms::default_bad_good();
    if !support::load_terms(run, &mut terms, true)? {
        return Err(support::failed(b"no terms defined".to_vec()));
    }
    if !support::next_check(run, &terms, None)? {
        return Ok(Outcome::Failed);
    }
    let names = read_bisect_names(run)?;
    let mut command: Vec<Vec<u8>> = Vec::new();
    if args.is_empty() {
        command.push(b"log".to_vec());
    } else if args[0].starts_with(b"-") {
        command.push(b"log".to_vec());
        command.extend(args.iter().cloned());
    } else if args[0] == b"log" {
        command.push(b"log".to_vec());
        command.extend(args[1..].iter().cloned());
    } else if args[0] == b"git" {
        let Some(sub) = args.get(1) else {
            return Err(Error::unsupported("git bisect visualize without a command"));
        };
        if sub.as_slice() != b"log" {
            return Err(Error::unsupported(support::cat(&[
                b"git bisect visualize ",
                sub,
            ])));
        }
        command.push(b"log".to_vec());
        command.extend(args[2..].iter().cloned());
    } else if args[0] == b"tig" {
        return Err(Error::unsupported(b"git bisect visualize with tig".to_vec()));
    } else {
        return Err(Error::unsupported(support::cat(&[
            b"git bisect visualize ",
            &args[0],
        ])));
    }
    command.push(b"--bisect".to_vec());
    command.push(b"--".to_vec());
    command.extend(names);
    let log_args = &command[1..];
    let status = run.driver.visualize(log_args, &mut *run.out)?;
    if status == 0 {
        Ok(Outcome::Ok)
    } else {
        Err(Error::Status(status))
    }
}

