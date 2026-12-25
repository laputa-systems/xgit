//! `git rev-parse --parseopt`: parse a command's option specification from standard input
//! and print the normalized `set -- ...` line. Ported from upstream `builtin/rev-parse.c`
//! and the parts of `parse-options.c` that mode uses.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use crate::environment::Environment;
use crate::error::message;
use crate::quote;
use crate::{Error, Result};

const USAGE: &[u8] = b"git rev-parse --parseopt [<options>] -- [<args>...]";

const OPTIONS_WIDTH: usize = 26;

/// What the mode writes to standard output, or the request for help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Output(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arg {
    None,
    Required,
    Optional,
}

#[derive(Clone, Debug)]
struct SpecOption {
    short: Option<u8>,
    long: Option<Vec<u8>>,
    arg: Arg,
    negatable: bool,
    hidden: bool,
    argh: Option<Vec<u8>>,
    help: Vec<u8>,
    group: bool,
}

impl SpecOption {
    fn group(help: Vec<u8>) -> Self {
        Self {
            short: None,
            long: None,
            arg: Arg::None,
            negatable: true,
            hidden: false,
            argh: None,
            help,
            group: true,
        }
    }
}

struct Spec {
    usage: Vec<Vec<u8>>,
    options: Vec<SpecOption>,
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn skip_spaces(mut text: &[u8]) -> &[u8] {
    while text.first().is_some_and(|&byte| is_space(byte)) {
        text = &text[1..];
    }
    text
}

fn find_space(text: &[u8]) -> Option<usize> {
    text.iter().position(|&byte| is_space(byte))
}

fn lines(input: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = input;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.iter().position(|&byte| byte == b'\n');
        let (line, tail) = match end {
            Some(at) => (&rest[..at], &rest[at + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        rest = tail;
        Some(line)
    })
}

fn parse_spec(input: &[u8]) -> Result<Spec> {
    let mut all = lines(input);
    let mut usage = Vec::new();
    let mut found_separator = false;
    for line in all.by_ref() {
        if line == b"--" {
            found_separator = true;
            break;
        }
        usage.push(line.to_vec());
    }
    if !found_separator {
        return Err(Error::fatal("premature end of input"));
    }
    if usage.is_empty() {
        return Err(Error::fatal("no usage string given before the `--' separator"));
    }
    let mut options = Vec::new();
    for line in all {
        if line.is_empty() {
            continue;
        }
        let Some(space) = find_space(line) else {
            options.push(SpecOption::group(skip_spaces(line).to_vec()));
            continue;
        };
        if space == 0 {
            options.push(SpecOption::group(skip_spaces(line).to_vec()));
            continue;
        }
        let (token, after) = (&line[..space], skip_spaces(&line[space + 1..]));
        let flags_at = token.iter().position(|byte| b"*=?!".contains(byte)).unwrap_or(token.len());
        if flags_at == 0 {
            return Err(Error::fatal("missing opt-spec before option flags"));
        }
        let (short, long) = if flags_at == 1 {
            (Some(token[0]), None)
        } else if token[1] != b',' {
            (None, Some(token[..flags_at].to_vec()))
        } else {
            (Some(token[0]), Some(token[2..flags_at].to_vec()))
        };
        let mut arg = Arg::None;
        let mut negatable = true;
        let mut hidden = false;
        let mut at = flags_at;
        while at < token.len() {
            match token[at] {
                b'=' => arg = Arg::Required,
                b'?' => arg = Arg::Optional,
                b'!' => negatable = false,
                b'*' => hidden = true,
                _ => break,
            }
            at += 1;
        }
        let argh = (at < token.len()).then(|| token[at..].to_vec());
        options.push(SpecOption {
            short,
            long,
            arg,
            negatable,
            hidden,
            argh,
            help: after.to_vec(),
            group: false,
        });
    }
    Ok(Spec { usage, options })
}

fn usage_text(usage: &[Vec<u8>], options: &[SpecOption], full: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut saw_empty_line = false;
    let mut prefix: &[u8] = b"usage: ";
    for text in usage {
        if !saw_empty_line && text.is_empty() {
            saw_empty_line = true;
        }
        let mut parts: Vec<&[u8]> = text.split(|&byte| byte == b'\n').collect();
        if parts.is_empty() {
            parts.push(&[]);
        }
        for (number, line) in parts.into_iter().enumerate() {
            if saw_empty_line && !line.is_empty() {
                out.extend_from_slice(b"    ");
                out.extend_from_slice(line);
                out.push(b'\n');
            } else if saw_empty_line {
                out.push(b'\n');
            } else if number == 0 {
                out.extend_from_slice(prefix);
                out.extend_from_slice(line);
                out.push(b'\n');
            } else {
                out.extend_from_slice(b"       ");
                out.extend_from_slice(line);
                out.push(b'\n');
            }
        }
        prefix = b"   or: ";
    }
    let mut need_newline = true;
    for option in options {
        if option.group {
            out.push(b'\n');
            need_newline = false;
            if !option.help.is_empty() {
                out.extend_from_slice(&option.help);
                out.push(b'\n');
            }
            continue;
        }
        if !full && option.hidden {
            continue;
        }
        if need_newline {
            out.push(b'\n');
            need_newline = false;
        }
        out.extend_from_slice(b"    ");
        let mut positive: Option<Vec<u8>> = None;
        if let Some(short) = option.short {
            out.push(b'-');
            out.push(short);
        }
        if option.long.is_some() && option.short.is_some() {
            out.extend_from_slice(b", ");
        }
        if let Some(name) = &option.long {
            if !option.negatable {
                out.extend_from_slice(b"--");
            } else if let Some(rest) = name.strip_prefix(b"no-") {
                out.extend_from_slice(b"--");
                positive = Some(rest.to_vec());
            } else {
                out.extend_from_slice(b"--[no-]");
            }
            out.extend_from_slice(name);
        }
        let literal = option.argh.is_none()
            || option.argh.as_ref().is_some_and(|argh| argh.iter().any(|byte| b"()<>[]|".contains(byte)));
        if option.arg != Arg::None {
            let argh: &[u8] = option.argh.as_deref().unwrap_or(b"...");
            if option.arg == Arg::Optional {
                out.extend_from_slice(if option.long.is_some() { b"[=" } else { b"[" });
                if !literal {
                    out.push(b'<');
                }
                out.extend_from_slice(argh);
                if !literal {
                    out.push(b'>');
                }
                out.push(b']');
            } else {
                out.push(b' ');
                if !literal {
                    out.push(b'<');
                }
                out.extend_from_slice(argh);
                if !literal {
                    out.push(b'>');
                }
            }
        }
        let pos = 4 + flag_len(option);
        if !option.help.is_empty() {
            for line in option.help.split(|&byte| byte == b'\n') {
                if pos >= OPTIONS_WIDTH {
                    out.push(b'\n');
                    out.extend(std::iter::repeat_n(b' ', OPTIONS_WIDTH));
                } else {
                    out.extend(std::iter::repeat_n(b' ', OPTIONS_WIDTH - pos));
                }
                out.extend_from_slice(line);
            }
        }
        out.push(b'\n');
        if let Some(positive) = positive
            && !options.iter().any(|other| other.long.as_deref() == Some(positive.as_slice()))
        {
            out.extend_from_slice(b"    --");
            out.extend_from_slice(&positive);
            let pos = 4 + 2 + positive.len();
            if pos >= OPTIONS_WIDTH {
                out.push(b'\n');
                out.extend(std::iter::repeat_n(b' ', OPTIONS_WIDTH));
            } else {
                out.extend(std::iter::repeat_n(b' ', OPTIONS_WIDTH - pos));
            }
            out.extend_from_slice(b"opposite of --no-");
            out.extend_from_slice(&positive);
            out.push(b'\n');
        }
    }
    out.push(b'\n');
    out
}

fn flag_len(option: &SpecOption) -> usize {
    let mut len = 0;
    if option.short.is_some() {
        len += 2;
    }
    if option.long.is_some() && option.short.is_some() {
        len += 2;
    }
    if let Some(name) = &option.long {
        len += 2 + name.len();
        if option.negatable && !name.starts_with(b"no-") {
            len += 5;
        }
    }
    if option.arg != Arg::None {
        let literal = option.argh.is_none()
            || option.argh.as_ref().is_some_and(|argh| argh.iter().any(|byte| b"()<>[]|".contains(byte)));
        let argh_len = option.argh.as_ref().map_or(3, Vec::len);
        let extra = usize::from(!literal) * 2;
        len += match (option.arg, option.long.is_some()) {
            (Arg::Optional, true) => 3 + argh_len + extra,
            (Arg::Optional, false) => 2 + argh_len + extra,
            (Arg::Required, _) => 1 + argh_len + extra,
            (Arg::None, _) => 0,
        };
    }
    len
}

#[derive(Clone, Copy, Default)]
struct Settings {
    keep_dashdash: bool,
    stop_at_non_option: bool,
    shell_eval: bool,
    disallow_abbreviated: bool,
}

fn help_answer(usage: &[Vec<u8>], options: &[SpecOption], full: bool, shell_eval: bool) -> Error {
    let mut text = Vec::new();
    if shell_eval {
        text.extend_from_slice(b"cat <<\\EOF\n");
    }
    text.extend_from_slice(&usage_text(usage, options, full));
    if shell_eval {
        text.extend_from_slice(b"EOF\nexit 0\n");
    }
    Error::Usage { text, requested: true }
}

fn usage_error(error: Option<&[u8]>, usage: &[Vec<u8>], options: &[SpecOption]) -> Error {
    let mut text = Vec::new();
    if let Some(error) = error {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(error);
        text.push(b'\n');
    }
    text.extend_from_slice(&usage_text(usage, options, false));
    Error::Usage { text, requested: false }
}

fn error_only(message: Vec<u8>) -> Error {
    Error::Usage { text: [b"error: ".as_slice(), &message, b"\n"].concat(), requested: false }
}

fn optname(option: &SpecOption, short: bool, unset: bool) -> Vec<u8> {
    if short {
        let letter = option.short.unwrap_or_default();
        return [b"switch `".as_slice(), &[letter], b"'"].concat();
    }
    if unset {
        let name = option.long.as_deref().unwrap_or_default();
        return [b"option `no-".as_slice(), name, b"'"].concat();
    }
    [b"option `".as_slice(), option.long.as_deref().unwrap_or_default(), b"'"].concat()
}

struct LongHit {
    option: usize,
    unset: bool,
    stuck: Option<Vec<u8>>,
}

enum LongLookup {
    Found(LongHit),
    Ambiguous { other: (usize, bool), found: (usize, bool) },
    Unknown,
}

fn register_abbrev(
    abbrev: &mut Option<(usize, bool)>,
    other: &mut Option<(usize, bool)>,
    candidate: (usize, bool),
) {
    if let Some(previous) = *abbrev
        && previous != candidate
    {
        *other = Some(previous);
    }
    *abbrev = Some(candidate);
}

fn lookup_long(arg: &[u8], options: &[SpecOption], disallow_abbreviated: bool) -> Result<LongLookup> {
    let arg_end = arg.iter().position(|&byte| byte == b'=').unwrap_or(arg.len());
    let mut arg_start = &arg[..arg_end];
    let mut flags_unset = false;
    let mut arg_starts_with_no_no = false;
    if let Some(rest) = arg_start.strip_prefix(b"no-") {
        if let Some(rest) = rest.strip_prefix(b"no-") {
            arg_start = rest;
            arg_starts_with_no_no = true;
        } else {
            arg_start = rest;
            flags_unset = true;
        }
    }
    let mut abbrev: Option<(usize, bool)> = None;
    let mut other: Option<(usize, bool)> = None;
    for (index, option) in options.iter().enumerate() {
        let Some(name) = &option.long else { continue };
        let allow_unset = option.negatable;
        let mut long_name: &[u8] = name;
        let mut opt_unset = false;
        if let Some(rest) = long_name.strip_prefix(b"no-") {
            long_name = rest;
            opt_unset = true;
        } else if arg_starts_with_no_no {
            continue;
        }
        if (flags_unset ^ opt_unset) && !allow_unset {
            continue;
        }
        if let Some(rest) = arg_start.strip_prefix(long_name)
            && rest.is_empty()
        {
            let stuck = arg.get(arg_end + 1..).map(<[u8]>::to_vec);
            return Ok(LongLookup::Found(LongHit { option: index, unset: flags_unset ^ opt_unset, stuck }));
        }
        if long_name.starts_with(arg_start) {
            register_abbrev(&mut abbrev, &mut other, (index, flags_unset ^ opt_unset));
        }
        if allow_unset && b"no-".starts_with(arg) {
            register_abbrev(&mut abbrev, &mut other, (index, !opt_unset));
        }
    }
    if let Some(other) = other
        && let Some(found) = abbrev
    {
        return Ok(LongLookup::Ambiguous { other, found });
    }
    if let Some(found) = abbrev {
        if disallow_abbreviated {
            let name = &arg[..arg_end];
            return Err(Error::Fatal(message([&"disallowed abbreviated or ambiguous option '" as _, &name as _, &"'" as _])));
        }
        let mut hit = LongHit { option: found.0, unset: found.1, stuck: None };
        if arg_end < arg.len() {
            hit.stuck = Some(arg[arg_end + 1..].to_vec());
        }
        return Ok(LongLookup::Found(hit));
    }
    Ok(LongLookup::Unknown)
}

type OptionHandler<'a> = &'a mut dyn FnMut(&SpecOption, Option<&[u8]>, bool) -> Result<()>;

fn apply_value(
    option: &SpecOption,
    unset: bool,
    short: bool,
    stuck: Option<&[u8]>,
    next: Option<&[u8]>,
    on_option: OptionHandler<'_>,
) -> Result<bool> {
    let name = |unset: bool| optname(option, short, unset);
    if unset && stuck.is_some() {
        return Err(error_only(message([&name(true) as _, &" takes no value" as _])));
    }
    if unset && !option.negatable {
        return Err(error_only(message([&name(true) as _, &" isn't available" as _])));
    }
    if !short && stuck.is_some() && option.arg == Arg::None {
        return Err(error_only(message([&name(false) as _, &" takes no value" as _])));
    }
    match option.arg {
        Arg::None => {
            on_option(option, None, unset)?;
            Ok(false)
        }
        Arg::Optional => {
            if unset {
                on_option(option, None, true)?;
                Ok(false)
            } else {
                on_option(option, stuck, false)?;
                Ok(false)
            }
        }
        Arg::Required => {
            if unset {
                on_option(option, None, true)?;
                return Ok(false);
            }
            if let Some(value) = stuck {
                on_option(option, Some(value), false)?;
                return Ok(false);
            }
            let Some(value) = next else {
                return Err(error_only(message([&name(false) as _, &" requires a value" as _])));
            };
            on_option(option, Some(value), false)?;
            Ok(true)
        }
    }
}

fn parse_arguments(
    words: &[Vec<u8>],
    options: &[SpecOption],
    usage: &[Vec<u8>],
    settings: Settings,
    on_option: OptionHandler<'_>,
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let word = &words[at];
        if word.first() != Some(&b'-') || word.len() == 1 {
            if settings.stop_at_non_option {
                break;
            }
            out.push(word.clone());
            at += 1;
            continue;
        }
        if word == b"--" {
            if settings.keep_dashdash {
                out.push(word.clone());
            }
            at += 1;
            break;
        }
        if word == b"--end-of-options" {
            at += 1;
            break;
        }
        if words.len() == 1 && word == b"-h" {
            return Err(help_answer(usage, options, false, settings.shell_eval));
        }
        if word.starts_with(b"--") {
            let arg = &word[2..];
            if arg == b"help-all" {
                return Err(help_answer(usage, options, true, settings.shell_eval));
            }
            if arg == b"help" {
                return Err(help_answer(usage, options, false, settings.shell_eval));
            }
            let hit = match lookup_long(arg, options, settings.disallow_abbreviated)? {
                LongLookup::Found(hit) => hit,
                LongLookup::Ambiguous { other, found } => {
                    let spelling = |(index, unset): (usize, bool)| {
                        let name = options[index].long.as_deref().unwrap_or_default();
                        [if unset { b"no-" as &[u8] } else { b"" }, name].concat()
                    };
                    let text = message([
                        &"ambiguous option: " as _,
                        &arg as _,
                        &format!(" (could be --{} or --{})", String::from_utf8_lossy(&spelling(other)), String::from_utf8_lossy(&spelling(found))) as _,
                    ]);
                    return Err(error_only(text));
                }
                LongLookup::Unknown => {
                    if let Some(candidate) = typo_hint(arg, options) {
                        return Err(Error::Fatal(candidate));
                    }
                    return Err(usage_error(Some(&message([&"unknown option `" as _, &arg as _, &"'" as _])), usage, options));
                }
            };
            let next = (at + 1 < words.len()).then(|| words[at + 1].as_slice());
            let consumed_next = apply_value(
                &options[hit.option],
                hit.unset,
                false,
                hit.stuck.as_deref(),
                next,
                on_option,
            )?;
            at += 1 + usize::from(consumed_next);
            continue;
        }
        let bundle = &word[1..];
        let mut position = 0;
        let mut consumed_next = false;
        while position < bundle.len() {
            let letter = bundle[position];
            position += 1;
            let Some(index) = options.iter().position(|option| option.short == Some(letter)) else {
                if letter == b'h' {
                    return Err(help_answer(usage, options, false, settings.shell_eval));
                }
                let letter_text = [letter];
                let letter_slice: &[u8] = &letter_text;
                return Err(usage_error(
                    Some(&message([&"unknown switch `" as _, &letter_slice as _, &"'" as _])),
                    usage,
                    options,
                ));
            };
            let option = &options[index];
            if option.arg == Arg::None {
                on_option(option, None, false)?;
                continue;
            }
            let attached = (position < bundle.len()).then(|| bundle[position..].to_vec());
            position = bundle.len();
            let next = (at + 1 < words.len()).then(|| words[at + 1].as_slice());
            consumed_next = apply_value(option, false, true, attached.as_deref(), next, on_option)?;
        }
        at += 1 + usize::from(consumed_next);
    }
    out.extend_from_slice(&words[at..]);
    Ok(out)
}

fn typo_hint(_arg: &[u8], _options: &[SpecOption]) -> Option<Vec<u8>> {
    None
}

fn own_options() -> Vec<SpecOption> {
    let option = |name: &str, help: &str| SpecOption {
        short: None,
        long: Some(name.as_bytes().to_vec()),
        arg: Arg::None,
        negatable: true,
        hidden: false,
        argh: None,
        help: help.as_bytes().to_vec(),
        group: false,
    };
    vec![
        option("keep-dashdash", "keep the `--` passed as an arg"),
        option("stop-at-non-option", "stop parsing after the first non-option argument"),
        option("stuck-long", "output in stuck long form"),
    ]
}

pub fn run(environment: &Environment, arguments: &[OsString], input: &[u8]) -> Result<Vec<u8>> {
    let words: Vec<Vec<u8>> = arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let own = own_options();
    let own_usage = [USAGE.to_vec()];
    let disallow = environment.flag("GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS", false)?;
    let mut keep_dashdash = false;
    let mut stop_at_non_option = false;
    let mut stuck_long = false;
    let mut first = parse_arguments(
        &words,
        &own,
        &own_usage,
        Settings { keep_dashdash: true, stop_at_non_option: false, shell_eval: false, disallow_abbreviated: disallow },
        &mut |option, _value, unset| {
            match option.long.as_deref() {
                Some(b"keep-dashdash") => keep_dashdash = !unset,
                Some(b"stop-at-non-option") => stop_at_non_option = !unset,
                Some(b"stuck-long") => stuck_long = !unset,
                _ => {}
            }
            Ok(())
        },
    )?;
    if first.first().map(Vec::as_slice) != Some(b"--") {
        return Err(usage_error(None, &own_usage, &own));
    }
    first.remove(0);
    let spec = parse_spec(input)?;
    let mut parsed = b"set --".to_vec();
    let remaining = parse_arguments(
        &first,
        &spec.options,
        &spec.usage,
        Settings {
            keep_dashdash,
            stop_at_non_option,
            shell_eval: true,
            disallow_abbreviated: disallow,
        },
        &mut |option, value, unset| {
            if unset {
                parsed.extend_from_slice(b" --no-");
                parsed.extend_from_slice(option.long.as_deref().unwrap_or_default());
            } else if option.short.is_some() && (option.long.is_none() || !stuck_long) {
                parsed.extend_from_slice(b" -");
                parsed.push(option.short.unwrap_or_default());
            } else {
                parsed.extend_from_slice(b" --");
                parsed.extend_from_slice(option.long.as_deref().unwrap_or_default());
            }
            if let Some(value) = value {
                if !stuck_long {
                    parsed.push(b' ');
                } else if option.long.is_some() {
                    parsed.push(b'=');
                }
                quote::shell(value, &mut parsed);
            }
            Ok(())
        },
    )?;
    parsed.extend_from_slice(b" --");
    for word in &remaining {
        parsed.push(b' ');
        quote::shell(word, &mut parsed);
    }
    parsed.push(b'\n');
    Ok(parsed)
}
