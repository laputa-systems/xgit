//! `git bundle`: move objects and refs by archive. Ported from upstream `builtin/bundle.c`.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::bundle::{self, UnbundleOptions, VERIFY_BUNDLE_QUIET, VERIFY_BUNDLE_VERBOSE};
use xgit_core::error::message;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const CREATE_USAGE: &str =
    "git bundle create [-q | --quiet | --progress]\n                  [--version=<version>] <file> <git-rev-list-args>";
const VERIFY_USAGE: &str = "git bundle verify [-q | --quiet] <file>";
const LIST_HEADS_USAGE: &str = "git bundle list-heads <file> [<refname>...]";
const UNBUNDLE_USAGE: &str = "git bundle unbundle [--progress] <file> [<refname>...]";

static TOP: Syntax<()> = Syntax {
    usage: &[CREATE_USAGE, VERIFY_USAGE, LIST_HEADS_USAGE, UNBUNDLE_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CreateId {
    Quiet,
    Progress,
    AllProgress,
    AllProgressImplied,
    Version,
}

static CREATE: Syntax<CreateId> = Syntax {
    usage: &[CREATE_USAGE],
    options: &[
        Opt::new(CreateId::Quiet, "q", "quiet", "do not show progress meter"),
        Opt::new(CreateId::Progress, "", "progress", "show progress meter"),
        Opt::new(CreateId::AllProgress, "", "all-progress", "historical; same as --progress").hidden(),
        Opt::new(CreateId::AllProgressImplied, "", "all-progress-implied", "no-op (backward compatibility)")
            .hidden(),
        Opt::new(CreateId::Version, "", "version", "specify bundle format version").takes("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyId {
    Quiet,
}

static VERIFY: Syntax<VerifyId> = Syntax {
    usage: &[VERIFY_USAGE],
    options: &[Opt::new(VerifyId::Quiet, "q", "quiet", "do not show bundle details")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

static LIST_HEADS: Syntax<()> = Syntax {
    usage: &[LIST_HEADS_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnbundleId {
    Progress,
}

static UNBUNDLE: Syntax<UnbundleId> = Syntax {
    usage: &[UNBUNDLE_USAGE],
    options: &[Opt::new(UnbundleId::Progress, "", "progress", "show progress meter")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

fn need_file(syntax: &Syntax<impl Copy + PartialEq + 'static>) -> Error {
    let usage = match syntax.misuse(None) {
        Error::Usage { text, .. } => text,
        _ => Vec::new(),
    };
    let mut text = b"fatal: need a <file> argument\n\n".to_vec();
    text.extend_from_slice(&usage);
    Error::Usage { text, requested: false }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if matches!(arguments, [word] if word == "-h" || word == "--help" || word == "--help-all") {
        TOP.parse(&context.environment, arguments)?;
        return Ok(0);
    }
    let Some((word, rest)) = arguments.split_first() else {
        return Err(TOP.misuse(Some(b"need a subcommand")));
    };
    match word.as_bytes() {
        b"create" => create(context, rest),
        b"verify" => verify(context, rest),
        b"list-heads" => list_heads(context, rest),
        b"unbundle" => unbundle(context, rest),
        _ => Err(TOP.misuse(Some(&message([
            &"unknown subcommand: `" as _,
            &word.as_os_str() as _,
            &"'" as _,
        ])))),
    }
}

fn create(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = CREATE.parse(&context.environment, arguments)?;
    let mut progress = io::stderr().is_terminal();
    let mut version = -1i32;
    for event in &parsed.events {
        match event.id {
            CreateId::Quiet => progress = if event.negated { true } else { false },
            CreateId::Progress | CreateId::AllProgress => progress = !event.negated,
            CreateId::AllProgressImplied => {}
            CreateId::Version => version = crate::options::small_integer("option `version'", event.value.as_deref())?,
        }
    }
    let Some(file) = parsed.arguments.first() else { return Err(need_file(&CREATE)) };
    let Some(repository) = context.repository_if_any()? else {
        return Err(Error::fatal("Need a repository to create a bundle."));
    };
    let environment = context.environment.clone();
    let directory = context.directory()?.to_path_buf();
    let rev_args: Vec<Vec<u8>> = parsed.arguments[1..].iter().map(|word| word.as_bytes().to_vec()).collect();
    let path = Path::new(file);
    let mut sink = |bytes: &[u8]| context.write(bytes);
    bundle::create_bundle(
        &repository,
        &environment,
        &directory,
        path,
        &rev_args,
        version,
        progress,
        &mut sink,
    )?;
    Ok(0)
}

fn open_bundle(path: &OsString) -> Result<(bundle::Header, std::fs::File)> {
    if path.as_bytes() == b"-" {
        let mut file = bundle::stdin_file()?;
        let header = bundle::read_header_fd(&mut file, Some(b"<stdin>"))?;
        Ok((header, file))
    } else {
        bundle::read_bundle_header(Path::new(path))
    }
}

fn verify(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = VERIFY.parse(&context.environment, arguments)?;
    let mut quiet = false;
    for event in &parsed.events {
        match event.id {
            VerifyId::Quiet => quiet = !event.negated,
        }
    }
    let Some(file) = parsed.arguments.first() else { return Err(need_file(&VERIFY)) };
    let Some(repository) = context.repository_if_any()? else {
        return Err(Error::Failed { message: b"need a repository to verify a bundle".to_vec(), status: 1 });
    };
    let (header, _file) = open_bundle(file)?;
    let environment = context.environment.clone();
    let directory = context.directory()?.to_path_buf();
    let flags = if quiet { VERIFY_BUNDLE_QUIET } else { VERIFY_BUNDLE_VERBOSE };
    let mut stderr = io::stderr().lock();
    let mut out = |bytes: &[u8]| context.write(bytes);
    let status = bundle::verify_bundle(&repository, &environment, &directory, &header, flags, &mut out, &mut stderr)?;
    if status != 0 {
        return Ok(status);
    }
    let name: &[u8] = if file.as_bytes() == b"-" { b"<stdin>" } else { file.as_bytes() };
    let _ = stderr.write_all(name);
    let _ = stderr.write_all(b" is okay\n");
    Ok(0)
}

fn list_heads(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = LIST_HEADS.parse(&context.environment, arguments)?;
    let Some(file) = parsed.arguments.first() else { return Err(need_file(&LIST_HEADS)) };
    let (header, _file) = open_bundle(file)?;
    let names: Vec<Vec<u8>> = parsed.arguments[1..].iter().map(|word| word.as_bytes().to_vec()).collect();
    let mut out = |bytes: &[u8]| context.write(bytes);
    bundle::list_bundle_refs(&header, &names, &mut out)?;
    Ok(0)
}

fn unbundle(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = UNBUNDLE.parse(&context.environment, arguments)?;
    let mut progress = io::stderr().is_terminal();
    for event in &parsed.events {
        match event.id {
            UnbundleId::Progress => progress = !event.negated,
        }
    }
    let Some(file_path) = parsed.arguments.first() else { return Err(need_file(&UNBUNDLE)) };
    let Some(repository) = context.repository_if_any()? else {
        return Err(Error::fatal("Need a repository to unbundle."));
    };
    let (header, file) = open_bundle(file_path)?;
    let environment = context.environment.clone();
    let directory = context.directory()?.to_path_buf();
    let extra: Vec<Vec<u8>> = if progress {
        vec![b"-v".to_vec(), b"--progress-title".to_vec(), b"Unbundling objects".to_vec()]
    } else {
        Vec::new()
    };
    let names: Vec<Vec<u8>> = parsed.arguments[1..].iter().map(|word| word.as_bytes().to_vec()).collect();
    let mut stderr = io::stderr().lock();
    let mut out = |bytes: &[u8]| context.write(bytes);
    let status = bundle::unbundle(
        &repository,
        &environment,
        &directory,
        &header,
        file,
        &extra,
        &UnbundleOptions { flags: 0, fsck_msg_types: None },
        &mut out,
        &mut stderr,
    )?;
    if status != 0 {
        return Ok(status);
    }
    bundle::list_bundle_refs(&header, &names, &mut out)?;
    Ok(0)
}
