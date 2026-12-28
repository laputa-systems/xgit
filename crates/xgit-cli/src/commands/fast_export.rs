//! `git fast-export`: write a fast-import stream for a range of history.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::environment::Environment;
use xgit_core::fast_export::{
    self, FastExportContext, Options, ReencodeMode, SignMode, TagOfFilteredMode,
};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Progress,
    SignedTags,
    SignedCommits,
    TagOfFilteredObject,
    Reencode,
    ExportMarks,
    ImportMarks,
    ImportMarksIfExists,
    FakeMissingTagger,
    FullTree,
    UseDoneFeature,
    NoData,
    Refspec,
    Anonymize,
    AnonymizeMap,
    ReferenceExcludedParents,
    ShowOriginalIds,
    MarkTags,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git fast-export [<options>] [<revision-range>] [[--] <path>...]"],
    options: &[
        Opt::new(Id::Progress, "", "progress", "show progress after <n> objects").takes("n"),
        Opt::new(Id::SignedTags, "", "signed-tags", "select handling of signed tags")
            .takes("mode"),
        Opt::new(Id::SignedCommits, "", "signed-commits", "select handling of signed commits")
            .takes("mode"),
        Opt::new(
            Id::TagOfFilteredObject,
            "",
            "tag-of-filtered-object",
            "select handling of tags that tag filtered objects",
        )
        .takes("mode"),
        Opt::new(
            Id::Reencode,
            "",
            "reencode",
            "select handling of commit messages in an alternate encoding",
        )
        .takes("mode"),
        Opt::new(Id::ExportMarks, "", "export-marks", "dump marks to this file").takes("file"),
        Opt::new(Id::ImportMarks, "", "import-marks", "import marks from this file").takes("file"),
        Opt::new(
            Id::ImportMarksIfExists,
            "",
            "import-marks-if-exists",
            "import marks from this file if it exists",
        )
        .takes("file"),
        Opt::new(Id::FakeMissingTagger, "", "fake-missing-tagger", "fake a tagger when tags lack one"),
        Opt::new(Id::FullTree, "", "full-tree", "output full tree for each commit"),
        Opt::new(Id::UseDoneFeature, "", "use-done-feature", "use the done feature to terminate the stream"),
        Opt::new(Id::NoData, "", "no-data", "skip output of blob data"),
        Opt::new(Id::Refspec, "", "refspec", "apply refspec to exported refs").takes("refspec"),
        Opt::new(Id::Anonymize, "", "anonymize", "anonymize output"),
        Opt::new(Id::AnonymizeMap, "", "anonymize-map", "convert <from> to <to> in anonymized output")
            .takes("from:to")
            .no_negation(),
        Opt::new(
            Id::ReferenceExcludedParents,
            "",
            "reference-excluded-parents",
            "reference parents which are not in fast-export stream by object id",
        ),
        Opt::new(Id::ShowOriginalIds, "", "show-original-ids", "show original object ids of blobs/commits"),
        Opt::new(Id::MarkTags, "", "mark-tags", "label tags with mark ids"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn mode_error(long: &str, value: &[u8]) -> Error {
    Error::Usage {
        text: format!("error: unknown {long} mode: {}\n", String::from_utf8_lossy(value)).into_bytes(),
        requested: false,
    }
}

fn value_for<'a>(
    attached: Option<&'a [u8]>,
    words: &'a [OsString],
    index: &mut usize,
    long: &str,
) -> Result<&'a [u8]> {
    if let Some(value) = attached {
        return Ok(value);
    }
    *index += 1;
    words
        .get(*index)
        .map(|word| word.as_bytes())
        .ok_or_else(|| Error::Usage {
            text: format!("error: option `{long}' requires a value\n").into_bytes(),
            requested: false,
        })
}

fn parse_known(
    options: &mut Options,
    negated: bool,
    long: &str,
    attached: Option<&[u8]>,
    words: &[OsString],
    index: &mut usize,
) -> Result<bool> {
    let bool_option = |options: &mut Options, value: bool| -> bool {
        match long {
            "fake-missing-tagger" => options.fake_missing_tagger = value,
            "full-tree" => options.full_tree = value,
            "use-done-feature" => options.use_done_feature = value,
            "no-data" => options.no_data = value,
            "reference-excluded-parents" => options.reference_excluded_parents = value,
            "show-original-ids" => options.show_original_ids = value,
            "mark-tags" => options.mark_tags = value,
            "anonymize" => options.anonymize = value,
            _ => return false,
        }
        true
    };
    if negated {
        if long == "signed-tags" || long == "signed-commits" {
            return Ok(true);
        }
        if long == "tag-of-filtered-object" {
            options.tag_of_filtered_mode = TagOfFilteredMode::Abort;
            return Ok(true);
        }
        if long == "reencode" {
            options.reencode_mode = ReencodeMode::Abort;
            return Ok(true);
        }
        if long == "progress" {
            options.progress = 0;
            return Ok(true);
        }
        if long == "export-marks" {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            options.export_marks = None;
            return Ok(true);
        }
        if long == "import-marks" {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            options.import_marks = None;
            return Ok(true);
        }
        if long == "import-marks-if-exists" {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            options.import_marks_if_exists = None;
            return Ok(true);
        }
        if long == "refspec" {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            options.refspecs.clear();
            return Ok(true);
        }
        if bool_option(options, false) {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            return Ok(true);
        }
        return Ok(false);
    }
    match long {
        "progress" => {
            let value = value_for(attached, words, index, long)?;
            let number = crate::options::integer("option `progress'", OsStr::from_bytes(value))?;
            options.progress = i64::from(number);
            Ok(true)
        }
        "signed-tags" => {
            let value = value_for(attached, words, index, long)?;
            match SignMode::parse(value) {
                Some(mode) => options.signed_tag_mode = mode,
                None => return Err(mode_error("--signed-tags", value)),
            }
            Ok(true)
        }
        "signed-commits" => {
            let value = value_for(attached, words, index, long)?;
            match SignMode::parse(value) {
                Some(mode) => options.signed_commit_mode = mode,
                None => return Err(mode_error("--signed-commits", value)),
            }
            Ok(true)
        }
        "tag-of-filtered-object" => {
            let value = value_for(attached, words, index, long)?;
            match TagOfFilteredMode::parse(value) {
                Some(mode) => options.tag_of_filtered_mode = mode,
                None => {
                    return Err(Error::Usage {
                        text: format!(
                            "error: unknown tag-of-filtered mode: {}\n",
                            String::from_utf8_lossy(value)
                        )
                        .into_bytes(),
                        requested: false,
                    })
                }
            }
            Ok(true)
        }
        "reencode" => {
            let value = value_for(attached, words, index, long)?;
            match ReencodeMode::parse(value) {
                Some(mode) => options.reencode_mode = mode,
                None => return Err(mode_error("reencoding", value)),
            }
            Ok(true)
        }
        "export-marks" => {
            options.export_marks = Some(value_for(attached, words, index, long)?.to_vec());
            Ok(true)
        }
        "import-marks" => {
            options.import_marks = Some(value_for(attached, words, index, long)?.to_vec());
            Ok(true)
        }
        "import-marks-if-exists" => {
            options.import_marks_if_exists = Some(value_for(attached, words, index, long)?.to_vec());
            Ok(true)
        }
        "refspec" => {
            options.refspecs.push(value_for(attached, words, index, long)?.to_vec());
            Ok(true)
        }
        "anonymize" => {
            if attached.is_some() {
                return Err(takes_no_value(long));
            }
            options.anonymize = true;
            Ok(true)
        }
        "anonymize-map" => {
            let value = value_for(attached, words, index, long)?;
            let (key, mapped) = match value.iter().position(|&byte| byte == b':') {
                Some(at) => (&value[..at], &value[at + 1..]),
                None => (value, value),
            };
            if key.is_empty() || mapped.is_empty() {
                return Err(Error::Usage {
                    text: b"error: --anonymize-map token cannot be empty\n".to_vec(),
                    requested: false,
                });
            }
            options.anonymize_map.insert(key.to_vec(), mapped.to_vec());
            Ok(true)
        }
        _ => {
            if bool_option(options, true) {
                if attached.is_some() {
                    return Err(takes_no_value(long));
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

fn takes_no_value(long: &str) -> Error {
    Error::Usage {
        text: format!("error: option `{long}' takes no value\n").into_bytes(),
        requested: false,
    }
}

fn split_long(word: &[u8]) -> (&[u8], Option<&[u8]>) {
    match word.iter().position(|&byte| byte == b'=') {
        Some(at) => (&word[2..at], Some(&word[at + 1..])),
        None => (&word[2..], None),
    }
}

fn parse(
    environment: &Environment,
    arguments: &[OsString],
) -> Result<(Options, Vec<Vec<u8>>)> {
    let mut options = Options::default();
    let mut remaining: Vec<Vec<u8>> = Vec::new();
    let mut index = 0usize;
    while index < arguments.len() {
        let word = arguments[index].as_bytes();
        if word == b"--" {
            remaining.extend(arguments[index + 1..].iter().map(|word| word.as_bytes().to_vec()));
            break;
        }
        if word == b"--end-of-options" {
            remaining.extend(arguments[index..].iter().map(|word| word.as_bytes().to_vec()));
            break;
        }
        if word.len() > 1 && word[0] == b'-' && word != b"-" {
            if word.starts_with(b"--") {
                let (raw_name, attached) = split_long(word);
                let name = String::from_utf8_lossy(raw_name).into_owned();
                let exact = SYNTAX
                    .options
                    .iter()
                    .filter_map(|option| option.long)
                    .find(|long| *long == name);
                let (negated, long) = if exact.is_some() {
                    (false, name.clone())
                } else if let Some(base) = name.strip_prefix("no-") {
                    let exists = SYNTAX
                        .options
                        .iter()
                        .filter_map(|option| option.long)
                        .any(|long| long == base);
                    let negatable = SYNTAX
                        .options
                        .iter()
                        .find(|option| option.long == Some(base))
                        .is_some_and(|option| option.negatable);
                    if exists && negatable {
                        (true, base.to_owned())
                    } else {
                        remaining.push(word.to_vec());
                        index += 1;
                        continue;
                    }
                } else {
                    let _ = environment;
                    remaining.push(word.to_vec());
                    index += 1;
                    continue;
                };
                let mut parse_index = index;
                if parse_known(
                    &mut options,
                    negated,
                    &long,
                    attached,
                    arguments,
                    &mut parse_index,
                )? {
                    index = parse_index + 1;
                    continue;
                }
            }
            remaining.push(word.to_vec());
            index += 1;
            continue;
        }
        remaining.push(word.to_vec());
        index += 1;
    }
    Ok((options, remaining))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    if arguments.len() == 1 && matches!(arguments[0].as_bytes(), b"-h" | b"--help" | b"--help-all") {
        return match SYNTAX.parse(&context.environment, arguments) {
            Err(error) => Err(error),
            Ok(_) => Ok(0),
        };
    }
    let (options, remaining) = {
        let Context { environment, .. } = context;
        let environment: &Environment = environment;
        parse(environment, arguments)?
    };
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let mut stderr = io::stderr().lock();
    fast_export::run(
        FastExportContext {
            environment,
            repository: &repository,
            refs: &refs,
            odb: &odb,
            directory: &directory,
            output: &mut **out,
            error_output: &mut stderr,
        },
        options,
        &remaining,
    )
}
