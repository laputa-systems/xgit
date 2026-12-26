//! `git send-pack`: pushing objects over the Git protocol. Ported from upstream
//! `builtin/send-pack.c`.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _, Read as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::{self, Config};
use xgit_core::error::message;
use xgit_core::pktline;
use xgit_core::refspec::Refspec;
use xgit_core::send_pack::{self, Args, PushCertificate};
use xgit_core::transport;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

const USAGE: &str = "git send-pack [--mirror] [--dry-run] [--force]\n              [--receive-pack=<git-receive-pack>]\n              [--verbose] [--thin] [--atomic]\n              [--[no-]signed | --signed=(true|false|if-asked)]\n              [<host>:]<directory> (--all | <ref>...)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    ReceivePack,
    Exec,
    Remote,
    All,
    DryRun,
    Mirror,
    Force,
    Signed,
    PushOption,
    Progress,
    Thin,
    Atomic,
    StatelessRpc,
    Stdin,
    HelperStatus,
    ForceWithLease,
    ForceIfIncludes,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(Id::ReceivePack, "", "receive-pack", "receive pack program").takes("receive-pack"),
        Opt::new(Id::Exec, "", "exec", "receive pack program").takes("receive-pack"),
        Opt::new(Id::Remote, "", "remote", "remote name").takes("remote"),
        Opt::new(Id::All, "", "all", "push all refs"),
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Mirror, "", "mirror", "mirror all refs"),
        Opt::new(Id::Force, "f", "force", "force updates"),
        Opt::new(Id::Signed, "", "signed", "GPG sign the push").may_take("(yes|no|if-asked)"),
        Opt::new(Id::PushOption, "", "push-option", "option to transmit").takes("server-specific"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::Thin, "", "thin", "use thin pack"),
        Opt::new(Id::Atomic, "", "atomic", "request atomic transaction on remote side"),
        Opt::new(Id::StatelessRpc, "", "stateless-rpc", "use stateless RPC protocol"),
        Opt::new(Id::Stdin, "", "stdin", "read refs from stdin"),
        Opt::new(Id::HelperStatus, "", "helper-status", "print status from remote helper"),
        Opt::new(Id::ForceWithLease, "", "force-with-lease", "require old value of ref to be at this value")
            .may_take("<refname>:<expect>"),
        Opt::new(Id::ForceIfIncludes, "", "force-if-includes", "require remote updates to be integrated locally"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn push_cert_from_config(config: &Config) -> Result<PushCertificate> {
    let mut result = PushCertificate::Never;
    for entry in config.get_all("push.gpgsign") {
        let parsed = match entry.value.as_deref() {
            None => Some(true),
            Some(value) => config::parse_bool(value),
        };
        match parsed {
            Some(true) => result = PushCertificate::Always,
            Some(false) => result = PushCertificate::Never,
            None => {
                let value = entry.value.as_deref().unwrap_or_default();
                if value.eq_ignore_ascii_case(b"if-asked") {
                    result = PushCertificate::IfAsked;
                } else {
                    return Err(Error::Failed {
                        message: b"invalid value for 'push.gpgsign'".to_vec(),
                        status: 1,
                    });
                }
            }
        }
    }
    Ok(result)
}

struct Folded {
    args: Args,
    remote: Option<Vec<u8>>,
    from_stdin: bool,
    helper_status: bool,
    force_with_lease: bool,
}

fn quote_bad_option(option: &str, value: &[u8]) -> Error {
    Error::Fatal(message([&format!("bad {option} argument: ") as _, &value as _]))
}

fn fold(events: &[Event<Id>], default_cert: PushCertificate) -> Result<Folded> {
    let mut args = Args { push_cert: default_cert, ..Args::default() };
    let mut remote = None;
    let mut from_stdin = false;
    let mut helper_status = false;
    let mut verbosity = 0i32;
    let mut progress: Option<bool> = None;
    let mut force_with_lease = false;
    for event in events {
        let on = !event.negated;
        let value = event.value.as_ref().map(|value| value.as_bytes().to_vec());
        match event.id {
            Id::Verbose => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity >= 0 {
                    verbosity += 1;
                } else {
                    verbosity = 1;
                }
            }
            Id::Quiet => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity <= 0 {
                    verbosity -= 1;
                } else {
                    verbosity = -1;
                }
            }
            Id::ReceivePack | Id::Exec => {
                if let Some(value) = value {
                    args.receivepack = value;
                }
            }
            Id::Remote => {
                remote = if event.negated { None } else { value };
            }
            Id::All => args.send_all = on,
            Id::DryRun => args.dry_run = on,
            Id::Mirror => args.send_mirror = on,
            Id::Force => args.force_update = on,
            Id::Signed => {
                if event.negated {
                    args.push_cert = PushCertificate::Never;
                } else {
                    match value.as_deref() {
                        None => args.push_cert = PushCertificate::Always,
                        Some(value) => match config::parse_bool(value) {
                            Some(true) => args.push_cert = PushCertificate::Always,
                            Some(false) => args.push_cert = PushCertificate::Never,
                            None if value.eq_ignore_ascii_case(b"if-asked") => {
                                args.push_cert = PushCertificate::IfAsked;
                            }
                            None => return Err(quote_bad_option("signed", value)),
                        },
                    }
                }
            }
            Id::PushOption => {
                if event.negated {
                    args.push_options.clear();
                } else if let Some(value) = value {
                    args.push_options.push(value);
                }
            }
            Id::Progress => progress = Some(on),
            Id::Thin => args.use_thin_pack = on,
            Id::Atomic => args.atomic = on,
            Id::StatelessRpc => args.stateless_rpc = on,
            Id::Stdin => from_stdin = on,
            Id::HelperStatus => helper_status = on,
            Id::ForceWithLease => force_with_lease = on,
            Id::ForceIfIncludes => {}
        }
    }
    args.verbose = verbosity != 0;
    args.quiet = false;
    args.progress = progress.unwrap_or_else(|| !args.quiet && io::stderr().is_terminal());
    Ok(Folded { args, remote, from_stdin, helper_status, force_with_lease })
}

fn read_stdin_refspecs(stateless_rpc: bool, refspecs: &mut Refspec) -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    if stateless_rpc {
        loop {
            match pktline::read(&mut input) {
                Ok(pktline::Packet::Data(mut data)) => {
                    if data.last() == Some(&b'\n') {
                        data.pop();
                    }
                    refspecs.append(&data)?;
                }
                Ok(_) => break,
                Err(pktline::ReadError::Closed) => break,
                Err(error) => return Err(Error::fatal(error.message())),
            }
        }
        return Ok(());
    }
    let mut data = Vec::new();
    input
        .read_to_end(&mut data)
        .map_err(|error| Error::fatal(message([&"read error on input: " as _, &format!("{error}") as _])))?;
    let lines: Vec<&[u8]> = data.split(|&byte| byte == b'\n').collect();
    let count = if data.ends_with(b"\n") { lines.len().saturating_sub(1) } else { lines.len() };
    for line in lines.iter().take(count) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        refspecs.append(line)?;
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let config = repository.config.clone();
    let default_cert = push_cert_from_config(&config)?;
    let folded = fold(&parsed.events, default_cert)?;
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    if folded.force_with_lease {
        return Err(Error::unsupported("--force-with-lease"));
    }
    let mut refspecs = Refspec::new_push(repository.format.hash);
    for argument in &parsed.arguments[1..] {
        refspecs.append(argument.as_bytes())?;
    }
    if folded.from_stdin {
        read_stdin_refspecs(folded.args.stateless_rpc, &mut refspecs)?;
    }
    if (!refspecs.is_empty() && (folded.args.send_all || folded.args.send_mirror))
        || (folded.args.send_all && folded.args.send_mirror)
    {
        return Err(SYNTAX.misuse(None));
    }
    let remote = match folded.remote {
        Some(name) => transport::remote_get(
            &context.environment,
            &config,
            Some(&repository),
            repository.format.hash,
            Some(&name),
        )?,
        None => None,
    };
    let destination = parsed.arguments[0].as_bytes().to_vec();
    let environment = context.environment.clone();
    let directory = context.directory()?.to_path_buf();
    let mut stderr = io::stderr().lock();
    let status = send_pack::run(
        &repository,
        &environment,
        &directory,
        &destination,
        &mut refspecs,
        &folded.args,
        remote.as_ref(),
        folded.helper_status,
        &mut *context.out,
        &mut stderr,
    )?;
    Ok(status)
}
