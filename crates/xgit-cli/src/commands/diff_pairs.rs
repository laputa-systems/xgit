//! `git diff-pairs`: compare blob pairs given in the NUL-terminated raw diff format.
//! Ported from upstream `builtin/diff-pairs.c`.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::diff::{self, pairs, Options as DiffOptions};
use xgit_core::diffcore;
use xgit_core::index::Index;
use xgit_core::object_name::{Answer, Hint, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::{Context, write_error};

const SYNOPSIS: &str = "git diff-pairs -z [<diff-options>]";
const USAGE_OPTIONS: &str = r#"
Diff output format options
    -p, --patch           generate patch
    -s, --no-patch        suppress diff output
    -u                    generate patch
    -U, --unified[=<n>]   generate diffs with <n> lines context
    -W, --[no-]function-context
                          generate diffs with <n> lines context
    --raw                 generate the diff in raw format
    --patch-with-raw      synonym for '-p --raw'
    --patch-with-stat     synonym for '-p --stat'
    --numstat             machine friendly --stat
    --shortstat           output only the last line of --stat
    -X, --dirstat[=<param1>,<param2>...]
                          output the distribution of relative amount of changes for each sub-directory
    --cumulative          synonym for --dirstat=cumulative
    --dirstat-by-file[=<param1>,<param2>...]
                          synonym for --dirstat=files,<param1>,<param2>...
    --check               warn if changes introduce conflict markers or whitespace errors
    --summary             condensed summary such as creations, renames and mode changes
    --name-only           show only names of changed files
    --name-status         show only names and status of changed files
    --stat[=<width>[,<name-width>[,<count>]]]
                          generate diffstat
    --stat-width <width>  generate diffstat with a given width
    --stat-name-width <width>
                          generate diffstat with a given name width
    --stat-graph-width <width>
                          generate diffstat with a given graph width
    --stat-count <count>  generate diffstat with limited lines
    --[no-]compact-summary
                          generate compact summary in diffstat
    --binary              output a binary diff that can be applied
    --[no-]full-index     show full pre- and post-image object names on the "index" lines
    --[no-]color[=<when>] show colored diff
    --ws-error-highlight <kind>
                          highlight whitespace errors in the 'context', 'old' or 'new' lines in the diff
    -z                    do not munge pathnames and use NULs as output field terminators in --raw or --numstat
    --[no-]abbrev[=<n>]   use <n> digits to display object names
    --src-prefix <prefix> show the given source prefix instead of "a/"
    --dst-prefix <prefix> show the given destination prefix instead of "b/"
    --line-prefix <prefix>
                          prepend an additional prefix to every line of output
    --no-prefix           do not show any source or destination prefix
    --default-prefix      use default prefixes a/ and b/
    --inter-hunk-context <n>
                          show context between diff hunks up to the specified number of lines
    --output-indicator-new <char>
                          specify the character to indicate a new line instead of '+'
    --output-indicator-old <char>
                          specify the character to indicate an old line instead of '-'
    --output-indicator-context <char>
                          specify the character to indicate a context instead of ' '

Diff rename options
    -B, --break-rewrites[=<n>[/<m>]]
                          break complete rewrite changes into pairs of delete and create
    -M, --find-renames[=<n>]
                          detect renames
    -D, --irreversible-delete
                          omit the preimage for deletes
    -C, --find-copies[=<n>]
                          detect copies
    --[no-]find-copies-harder
                          use unmodified files as source to find copies
    --no-renames          disable rename detection
    --[no-]rename-empty   use empty blobs as rename source
    --[no-]follow[=<merges>]
                          continue listing the history of a file beyond renames
    -l <n>                limit to cheap rename/copy detection if the number of rename/copy targets exceeds this value

Diff algorithm options
    --minimal             produce the smallest possible diff
    -w, --ignore-all-space
                          ignore whitespace when comparing lines
    -b, --ignore-space-change
                          ignore changes in amount of whitespace
    --ignore-space-at-eol ignore changes in whitespace at EOL
    --ignore-cr-at-eol    ignore carrier-return at the end of line
    --ignore-blank-lines  ignore changes whose lines are all blank
    -I, --[no-]ignore-matching-lines <regex>
                          ignore changes whose all lines match <regex>
    --[no-]indent-heuristic
                          heuristic to shift diff hunk boundaries for easy reading
    --patience            generate diff using the "patience diff" algorithm
    --histogram           generate diff using the "histogram diff" algorithm
    --diff-algorithm <algorithm>
                          choose a diff algorithm
    --anchored <text>     generate diff using the "anchored diff" algorithm
    --word-diff[=<mode>]  show word diff, using <mode> to delimit changed words
    --word-diff-regex <regex>
                          use <regex> to decide what a word is
    --color-words[=<regex>]
                          equivalent to --word-diff=color --word-diff-regex=<regex>
    --[no-]color-moved[=<mode>]
                          moved lines of code are colored differently
    --[no-]color-moved-ws <mode>
                          how white spaces are ignored in --color-moved

Other diff options
    --[no-]relative[=<prefix>]
                          when run from subdir, exclude changes outside and show relative paths
    -a, --[no-]text       treat all files as text
    -R                    swap two inputs, reverse the diff
    --[no-]exit-code      exit with 1 if there were differences, 0 otherwise
    --[no-]quiet          disable all output of the program
    --[no-]ext-diff       allow an external diff helper to be executed
    --[no-]textconv       run external text conversion filters when comparing binary files
    --ignore-submodules[=<when>]
                          ignore changes to submodules in the diff generation
    --submodule[=<format>]
                          specify how differences in submodules are shown
    --ita-invisible-in-index
                          hide 'git add -N' entries from the index
    --ita-visible-in-index
                          treat 'git add -N' entries as real in the index
    -S <string>           look for differences that change the number of occurrences of the specified string
    -G <regex>            look for differences that change the number of occurrences of the specified regex
    --pickaxe-all         show all changes in the changeset with -S or -G
    --pickaxe-regex       treat <string> in -S as extended POSIX regular expression
    -O <file>             control the order in which files appear in the output
    --rotate-to <path>    show the change in the specified path first
    --skip-to <path>      skip the output to the specified path
    --find-object <object-id>
                          look for differences that change the number of occurrences of the specified object
    --diff-filter [(A|C|D|M|R|T|U|X|B)...[*]]
                          select files by diff type
    --max-depth <depth>   maximum tree depth to recurse
    --output <file>       output to a specific file

"#;

fn usage_with_options() -> Vec<u8> {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(SYNOPSIS.as_bytes());
    text.push(b'\n');
    text.extend_from_slice(USAGE_OPTIONS.as_bytes());
    text
}

fn usage_error(message: &[u8]) -> Error {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(message);
    text.push(b'\n');
    Error::Usage { text, requested: false }
}

fn unknown_long(name: &[u8]) -> Error {
    let mut text = b"error: unknown option `".to_vec();
    text.extend_from_slice(name);
    text.extend_from_slice(b"'\n");
    text.extend_from_slice(&usage_with_options());
    Error::Usage { text, requested: false }
}

fn unknown_switch(byte: u8) -> Error {
    let mut text = b"error: unknown switch `".to_vec();
    text.push(byte);
    text.extend_from_slice(b"'\n");
    text.extend_from_slice(&usage_with_options());
    Error::Usage { text, requested: false }
}

fn parse_arguments(
    arguments: &[OsString],
    options: &mut DiffOptions,
    revision_words: &mut Vec<Vec<u8>>,
    path_words: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let words: Vec<&[u8]> = arguments.iter().map(|word| word.as_bytes()).collect();
    let mut i = 0usize;
    let mut after_dashdash = false;
    while i < words.len() {
        let word = words[i];
        if after_dashdash {
            path_words.push(word.to_vec());
            i += 1;
            continue;
        }
        if word == b"--" {
            after_dashdash = true;
            i += 1;
            continue;
        }
        if word.len() > 1 && word[0] == b'-' {
            if word.starts_with(b"--") {
                let (name, value) = match word.iter().position(|&byte| byte == b'=') {
                    Some(at) => (&word[..at], Some(&word[at + 1..])),
                    None => (word, None),
                };
                let next = words.get(i + 1).copied();
                match diff::options::parse_long(options, &name[2..], value, next)? {
                    Some(consumed_next) => {
                        if consumed_next {
                            i += 1;
                        }
                    }
                    None => return Err(unknown_long(&name[2..])),
                }
            } else {
                let bundle = &word[1..];
                let mut at = 0usize;
                while at < bundle.len() {
                    let byte = bundle[at];
                    let rest = &bundle[at + 1..];
                    let next = words.get(i + 1).copied();
                    match diff::options::parse_short(options, char::from(byte), rest, next)? {
                        Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                            if consumed_next {
                                i += 1;
                            }
                            if took_rest || consumed_next {
                                break;
                            }
                            at += 1;
                        }
                        None => return Err(unknown_switch(byte)),
                    }
                }
            }
            i += 1;
            continue;
        }
        revision_words.push(word.to_vec());
        i += 1;
    }
    Ok(())
}

fn looks_like_pathspec(word: &[u8]) -> bool {
    if word.starts_with(b":/") || matches!(word, b":!" | b":^") {
        return true;
    }
    let mut escaped = false;
    for &byte in word {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if matches!(byte, b'*' | b'?' | b'[') {
            return true;
        }
    }
    false
}

fn path_exists(context: &Context<'_>, word: &[u8]) -> Result<bool> {
    let directory = context.directory()?;
    let path = directory.join(OsStr::from_bytes(word));
    Ok(path.symlink_metadata().is_ok())
}

fn ambiguous_argument(word: &[u8], first: bool) -> Error {
    let mut text = Vec::new();
    if first {
        text.extend_from_slice(b"ambiguous argument '");
        text.extend_from_slice(word);
        text.extend_from_slice(
            b"': unknown revision or path not in the working tree.\n\
              Use '--' to separate paths from revisions, like this:\n\
              'git <command> [<revision>...] -- [<file>...]'",
        );
    } else {
        text.extend_from_slice(word);
        text.extend_from_slice(
            b": no such path in the working tree.\n\
              Use 'git <command> -- <path>...' to specify paths that do not exist locally.",
        );
    }
    Error::Fatal(text)
}

fn read_line<R: BufRead>(reader: &mut R, buffer: &mut Vec<u8>) -> Result<bool> {
    buffer.clear();
    let read = reader.read_until(0, buffer).map_err(|error| {
        Error::fatal(format!(
            "cannot read from standard input: {}",
            xgit_core::error::errno_text(&error)
        ))
    })?;
    if read == 0 {
        return Ok(false);
    }
    if buffer.last() == Some(&0) {
        buffer.pop();
    }
    Ok(true)
}

fn flush_batch(
    context: &mut Context<'_>,
    options: &mut DiffOptions,
    queue: &mut Vec<diff::FilePair>,
    env: &diff::DiffEnv<'_>,
    terminator: bool,
) -> Result<()> {
    diffcore::standard(options, queue, env.odb)?;
    let mut out = Vec::new();
    diff::flush(options, queue, env, &mut out)?;
    queue.clear();
    if terminator {
        out.push(0);
    }
    if !out.is_empty() {
        context.write(&out)?;
        context.out.flush().map_err(|error| write_error(&error))?;
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if matches!(arguments, [word] if word == "-h" || word == "--help-all") {
        return Err(Error::Usage { text: usage_with_options(), requested: true });
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let prefix = repository.prefix(&directory);
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
    let mut options = DiffOptions::new();
    options.read_basic_config(&repository.config)?;
    if let Some(prefix) = &prefix {
        let bytes = prefix.as_bytes();
        if !bytes.is_empty() {
            options.prefix = Some(bytes.to_vec());
        }
    }
    let mut revision_words = Vec::new();
    let mut path_words = Vec::new();
    parse_arguments(arguments, &mut options, &mut revision_words, &mut path_words)?;

    let mut have_revision = false;
    let mut have_pathspec = !path_words.is_empty();
    for (index, word) in revision_words.iter().enumerate() {
        let hint = xgit_core::object_name::Options { hint: Hint::Any, ..Default::default() };
        if matches!(names.resolve(word, &hint)?, Answer::Found(_)) {
            have_revision = true;
        } else if looks_like_pathspec(word) || path_exists(context, word)? {
            have_pathspec = true;
        } else {
            return Err(ambiguous_argument(word, index == 0));
        }
    }

    options.finalize(repository.format.hash, &repository.config)?;
    if options.relative_name && options.prefix_length > 0 {
        return Err(Error::unsupported("diff-pairs --relative from a subdirectory"));
    }
    if options.line_termination != 0 {
        return Err(usage_error(b"working without -z is not supported"));
    }
    if have_pathspec {
        return Err(usage_error(b"pathspec arguments not supported"));
    }
    if have_revision {
        return Err(usage_error(b"revision arguments not allowed"));
    }
    if options.output_format == 0 {
        options.output_format = diff::DIFF_FORMAT_PATCH;
    }

    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let ellipsis = context
        .environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));
    let mut attributes = Attributes::load(
        &context.environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
        attributes.set_direction(xgit_core::attributes::Direction::Index);
    }
    let index_path = Index::path(&repository, &context.environment, &directory);
    let index = Index::read(&index_path, repository.format.hash, odb.notices())?;
    let sources = Sources {
        repository: Some(&repository),
        odb: Some(&odb),
        index: Some(&index),
    };
    let env = diff::DiffEnv {
        odb: &odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources,
        quote_path,
        ellipsis,
    };

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut queue: Vec<diff::FilePair> = Vec::new();
    let mut meta = Vec::new();
    let mut path = Vec::new();
    let mut destination = Vec::new();
    loop {
        if !read_line(&mut reader, &mut meta)? {
            break;
        }
        if meta.is_empty() {
            flush_batch(context, &mut options, &mut queue, &env, true)?;
            continue;
        }
        let parsed = pairs::parse_meta(&meta, repository.format.hash)?;
        if !read_line(&mut reader, &mut path)? {
            return Err(Error::fatal("got EOF while reading path"));
        }
        match parsed.status {
            b'A' => {
                if let Some(pair) = pairs::queue_addremove(
                    &mut queue,
                    &options,
                    b'+',
                    parsed.mode_b,
                    &parsed.oid_b,
                    path.clone(),
                ) {
                    pair.status = diff::STATUS_ADDED;
                }
            }
            b'D' => {
                if let Some(pair) = pairs::queue_addremove(
                    &mut queue,
                    &options,
                    b'-',
                    parsed.mode_a,
                    &parsed.oid_a,
                    path.clone(),
                ) {
                    pair.status = diff::STATUS_DELETED;
                }
            }
            b'T' | b'M' => {
                if let Some(pair) = pairs::queue_change(
                    &mut queue,
                    &options,
                    parsed.mode_a,
                    parsed.mode_b,
                    &parsed.oid_a,
                    &parsed.oid_b,
                    path.clone(),
                ) {
                    pair.status = parsed.status;
                }
            }
            b'R' | b'C' => {
                if !read_line(&mut reader, &mut destination)? {
                    return Err(Error::fatal("got EOF while reading destination path"));
                }
                let score = pairs::parse_rename_score(&parsed.rest)?;
                pairs::queue_rename_copy(
                    &mut queue,
                    parsed.mode_a,
                    parsed.mode_b,
                    &parsed.oid_a,
                    &parsed.oid_b,
                    path.clone(),
                    destination.clone(),
                    parsed.status,
                    score,
                );
            }
            other => {
                let mut text = b"unknown diff status: ".to_vec();
                text.push(other);
                return Err(Error::Fatal(text));
            }
        }
    }
    flush_batch(context, &mut options, &mut queue, &env, false)?;
    let mut status = 0u8;
    if options.exit_with_status && options.has_changes {
        status |= 1;
    }
    if options.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0 && options.check_failed {
        status |= 2;
    }
    Ok(status)
}
