//! `git fast-import`: read a fast-import stream from standard input.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::environment::Environment;
use xgit_core::fast_import::{self, FastImportContext, Options};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Argument, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Group,
    DateFormat,
    Stats,
    Quiet,
    Force,
    Done,
    MaxPackSize,
    BigFileThreshold,
    Depth,
    ActiveBranches,
    ImportMarks,
    ImportMarksIfExists,
    ExportMarks,
    RelativeMarks,
    RewriteFrom,
    RewriteTo,
    SignedCommits,
    SignedTags,
    AllowUnsafe,
    ExportPackEdges,
    CatBlobFd,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git fast-import [<options>]"],
    options: &[
        Opt::group(Id::Group, "Common"),
        Opt::new(Id::DateFormat, "", "date-format", "format of the commit/tag dates")
            .takes("fmt")
            .no_negation(),
        Opt::new(Id::Stats, "", "stats", "display some basic statistics (objects, packfiles and memory)")
            .no_negation(),
        Opt::new(Id::Quiet, "", "quiet", "disable the output shown by --stats").no_negation(),
        Opt::new(Id::Force, "", "force", "force updating modified existing branches").no_negation(),
        Opt::new(Id::Done, "", "done", "require a terminating 'done' command").no_negation(),
        Opt::new(Id::MaxPackSize, "", "max-pack-size", "maximum size of each output pack file")
            .takes("n")
            .no_negation(),
        Opt::new(Id::BigFileThreshold, "", "big-file-threshold", "maximum size of a blob that will be deltified")
            .takes("n")
            .no_negation(),
        Opt::new(Id::Depth, "", "depth", "maximum delta depth").takes("n").no_negation(),
        Opt::new(Id::ActiveBranches, "", "active-branches", "maximum number of branches to maintain active")
            .takes("n")
            .no_negation(),
        Opt::group(Id::Group, "Marks"),
        Opt::new(Id::ImportMarks, "", "import-marks", "import marks from <file>")
            .takes("file")
            .no_negation(),
        Opt::new(Id::ImportMarksIfExists, "", "import-marks-if-exists", "import marks from <file> if it exists")
            .takes("file")
            .no_negation(),
        Opt::new(Id::ExportMarks, "", "export-marks", "dump marks to <file>").takes("file").no_negation(),
        Opt::new(
            Id::RelativeMarks,
            "",
            "relative-marks",
            "are --(import|export)-marks= paths relative to '.git/info/fast-import'?",
        ),
        Opt::group(Id::Group, "Submodule rewrite"),
        Opt::new(
            Id::RewriteFrom,
            "",
            "rewrite-submodules-from",
            "rewrite object IDs for submodule <name> from <filename>",
        )
        .takes("name:filename")
        .no_negation(),
        Opt::new(
            Id::RewriteTo,
            "",
            "rewrite-submodules-to",
            "rewrite object IDs for submodule <name> to <filename>",
        )
        .takes("name:filename")
        .no_negation(),
        Opt::group(Id::Group, "Signing"),
        Opt::new(Id::SignedCommits, "", "signed-commits", "how to handle signed commits")
            .takes("mode")
            .no_negation(),
        Opt::new(Id::SignedTags, "", "signed-tags", "how to handle signed tags").takes("mode").no_negation(),
        Opt::new(Id::AllowUnsafe, "", "allow-unsafe-features", "allow unsafe mark commands from the stream")
            .hidden()
            .no_negation(),
        Opt::new(Id::ExportPackEdges, "", "export-pack-edges", "dump edge commits to <file>")
            .takes("file")
            .hidden()
            .no_negation(),
        Opt::new(Id::CatBlobFd, "", "cat-blob-fd", "write some responses to <fd> instead of stdout")
            .takes("fd")
            .hidden()
            .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 {
        let word = arguments[0].as_bytes();
        if word == b"--git-completion-helper" || word == b"--git-completion-helper-all" {
            let all = word == b"--git-completion-helper-all";
            let text = completion(all);
            context.write(text.as_bytes())?;
            return Ok(0);
        }
        if word == b"--help-all" {
            return match SYNTAX.parse(&context.environment, arguments) {
                Err(Error::Usage { text, requested }) => {
                    let marker = b"    --allow-unsafe-features";
                    let at = text.windows(marker.len()).position(|window| window == marker);
                    if let Some(at) = at {
                        let mut patched = Vec::with_capacity(text.len() + 11);
                        patched.extend_from_slice(&text[..at]);
                        patched.extend_from_slice(b"\nAdvanced\n");
                        patched.extend_from_slice(&text[at..]);
                        Err(Error::Usage { text: patched, requested })
                    } else {
                        Err(Error::Usage { text, requested })
                    }
                }
                Err(error) => Err(error),
                Ok(_) => Ok(0),
            };
        }
        if matches!(word, b"-h" | b"--help") {
            return match SYNTAX.parse(&context.environment, arguments) {
                Err(error) => Err(error),
                Ok(_) => Ok(0),
            };
        }
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    if odb.compat().is_some() {
        return Err(Error::unsupported("fast-import in a repository with extensions.compatObjectFormat"));
    }
    let options = Options::from_config(&repository.config, &repository.git_dir)?;
    let early_allow_unsafe = early_allow_unsafe(&context.environment, arguments)?;
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let mut stderr = io::stderr().lock();
    let mut input = io::stdin().lock();
    let mut parse_arguments = |options: &mut Options| -> Result<()> {
        let parsed = SYNTAX.parse(environment, arguments)?;
        for event in &parsed.events {
            let value = event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default();
            match event.id {
                Id::Group => {}
                Id::DateFormat => options.option_date_format(value)?,
                Id::Stats => options.option_stats(),
                Id::Quiet => options.option_quiet(),
                Id::Force => options.option_force(!event.negated),
                Id::Done => options.option_done(!event.negated),
                Id::MaxPackSize => options.option_max_pack_size(value)?,
                Id::BigFileThreshold => options.option_big_file_threshold(value)?,
                Id::Depth => options.option_depth(value)?,
                Id::ActiveBranches => options.option_active_branches(value)?,
                Id::ImportMarks => options.option_import_marks(value, false, false)?,
                Id::ImportMarksIfExists => options.option_import_marks(value, false, true)?,
                Id::ExportMarks => options.option_export_marks(value),
                Id::RelativeMarks => options.option_relative_marks(!event.negated),
                Id::RewriteFrom => options.option_rewrite_submodules(value, true)?,
                Id::RewriteTo => options.option_rewrite_submodules(value, false)?,
                Id::SignedCommits => options.option_signed_commits(value)?,
                Id::SignedTags => options.option_signed_tags(value)?,
                Id::AllowUnsafe => options.set_allow_unsafe(!event.negated),
                Id::ExportPackEdges => options.option_export_pack_edges(value)?,
                Id::CatBlobFd => options.option_cat_blob_fd(value)?,
            }
        }
        if !parsed.arguments.is_empty() {
            return Err(SYNTAX.misuse(None));
        }
        Ok(())
    };
    let fast_context = FastImportContext {
        environment,
        repository: &repository,
        refs: &refs,
        odb: &odb,
        directory: &directory,
        input: &mut input,
        output: &mut **out,
        error_output: &mut stderr,
    };
    fast_import::run(fast_context, options, &mut parse_arguments, early_allow_unsafe)
}

fn completion(all: bool) -> String {
    let mut words = Vec::new();
    for option in SYNTAX.options {
        let Some(long) = option.long else { continue };
        if !all && option.hidden {
            continue;
        }
        let suffix = if matches!(option.argument, Argument::None) { "" } else { "=" };
        words.push(format!("--{long}{suffix}"));
    }
    if all || !SYNTAX.options.iter().any(|option| option.long == Some("relative-marks") && option.hidden) {
        words.push("--no-relative-marks".to_owned());
    }
    format!("{}\n", words.join(" "))
}

fn early_allow_unsafe(environment: &Environment, arguments: &[OsString]) -> Result<bool> {
    let no_abbreviations = environment.flag("GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS", false)?;
    let mut allowed = false;
    let mut index = 0usize;
    while index < arguments.len() {
        let word = arguments[index].as_bytes();
        if word.len() < 2 || word[0] != b'-' || word == b"-" || word == b"--" || word == b"--end-of-options" {
            break;
        }
        let Some(long) = word.strip_prefix(b"--") else { break };
        let (name, attached) = match long.iter().position(|&byte| byte == b'=') {
            Some(at) => (&long[..at], true),
            None => (long, false),
        };
        let (asked, negated) = match name.strip_prefix(b"no-") {
            Some(rest) => (rest, true),
            None => (name, false),
        };
        let mut matched: Option<&Opt<Id>> = None;
        let mut candidates = 0usize;
        for option in SYNTAX.options {
            let Some(found) = option.long else { continue };
            if found.as_bytes() == asked {
                if negated && !option.negatable {
                    continue;
                }
                matched = Some(option);
                candidates = 1;
                break;
            }
            if !no_abbreviations && !negated && found.as_bytes().starts_with(name) {
                matched = Some(option);
                candidates += 1;
            }
        }
        if candidates != 1 {
            break;
        }
        let Some(option) = matched else { break };
        if option.id == Id::AllowUnsafe && !negated && matches!(option.argument, Argument::None) {
            allowed = true;
        }
        let takes_argument = !matches!(option.argument, Argument::None);
        if takes_argument && !attached {
            if index + 1 >= arguments.len() {
                break;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    Ok(allowed)
}

