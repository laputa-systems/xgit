//! Command-line parsing with the exact behavior of upstream `parse-options.c`: bundled
//! short options, `--no-` forms, unique abbreviations, generated usage text.
//!
//! A command describes its options as data, tagged with its own enum, and folds the
//! returned events in order. Nothing is written through the option table.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::{Error, Result, config};

const OPTION_COLUMN: usize = 26;

#[allow(dead_code, reason = "upstream argument kinds, available to every command")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argument {
    None,
    /// `--name=value`, `--name value` or `-nvalue`. The text is the placeholder.
    Required(&'static str),
    /// `--name[=value]` or `-n[value]`; never the next word.
    Optional(&'static str),
}

/// One row of a command's option table.
#[derive(Clone, Copy, Debug)]
pub struct Opt<Id> {
    pub id: Id,
    pub short: Option<char>,
    pub long: Option<&'static str>,
    pub argument: Argument,
    pub help: &'static str,
    /// Whether `--no-<long>` exists. Upstream `PARSE_OPT_NONEG` clears it.
    pub negatable: bool,
    /// Left out of `-h` but shown by `--help-all`.
    pub hidden: bool,
    /// Options in one mode group exclude each other. Upstream `PARSE_OPT_CMDMODE`.
    pub mode: bool,
    /// A heading in the usage text rather than an option.
    group: bool,
}

#[allow(dead_code, reason = "upstream option attributes, available to every command")]
impl<Id> Opt<Id> {
    /// `short` or `long` may be empty, as upstream writes `0` or `NULL`.
    pub const fn new(id: Id, short: &'static str, long: &'static str, help: &'static str) -> Self {
        let short = if short.is_empty() { None } else { Some(short.as_bytes()[0] as char) };
        let long = if long.is_empty() { None } else { Some(long) };
        Self {
            id,
            short,
            long,
            argument: Argument::None,
            help,
            negatable: true,
            hidden: false,
            mode: false,
            group: false,
        }
    }

    pub const fn group(id: Id, heading: &'static str) -> Self {
        let mut row = Self::new(id, "", "", heading);
        row.group = true;
        row
    }

    pub const fn takes(mut self, placeholder: &'static str) -> Self {
        self.argument = Argument::Required(placeholder);
        self
    }

    pub const fn may_take(mut self, placeholder: &'static str) -> Self {
        self.argument = Argument::Optional(placeholder);
        self
    }

    pub const fn no_negation(mut self) -> Self {
        self.negatable = false;
        self
    }

    pub const fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    /// Marks a mode switch, which upstream never lets the user negate.
    pub const fn mode(mut self) -> Self {
        self.mode = true;
        self.negatable = false;
        self
    }
}

/// One option as it appeared, in command-line order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event<Id> {
    pub id: Id,
    pub negated: bool,
    /// The value, or `None` when the option was negated or its optional value left out.
    pub value: Option<OsString>,
}

#[derive(Debug)]
pub struct Parsed<Id> {
    pub events: Vec<Event<Id>>,
    pub arguments: Vec<OsString>,
}

/// Departures from the default parsing rules, named after the upstream flags.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rules {
    pub keep_dashdash: bool,
    pub stop_at_non_option: bool,
    pub keep_unknown: bool,
}

pub struct Syntax<Id: 'static> {
    pub usage: &'static [&'static str],
    pub options: &'static [Opt<Id>],
    pub rules: Rules,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Spelling {
    Short,
    Long,
    Negated,
}

enum Lookup<'a, Id> {
    Match(&'a Opt<Id>, Spelling, Option<&'a [u8]>),
    Abbreviated(&'a Opt<Id>, Spelling, Option<&'a [u8]>),
    Ambiguous(String, String),
    Unknown,
}

impl<Id: Copy + PartialEq> Syntax<Id> {
    pub fn parse(&self, environment: &Environment, arguments: &[OsString]) -> Result<Parsed<Id>> {
        debug_assert!(self.names_are_unique(), "an option name is declared twice");
        let mut parser = Parser {
            syntax: self,
            words: arguments,
            parsed: Parsed { events: Vec::new(), arguments: Vec::new() },
            mode: None,
        };
        let no_abbreviations = environment.flag("GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS", false)?;
        let alone = arguments.len() == 1;
        while let Some((word, rest)) = parser.words.split_first() {
            let bytes = word.as_bytes();
            if bytes.first() != Some(&b'-') || bytes.len() == 1 {
                if self.rules.stop_at_non_option {
                    break;
                }
                parser.parsed.arguments.push(word.clone());
                parser.words = rest;
                continue;
            }
            if alone && word == "-h" {
                return Err(self.help(false));
            }
            if alone && (word == "--git-completion-helper" || word == "--git-completion-helper-all") {
                return Err(Error::unsupported(word.as_bytes()));
            }
            if word == "--" {
                if !self.rules.keep_dashdash {
                    parser.words = rest;
                }
                break;
            }
            if word == "--end-of-options" {
                if !self.rules.keep_unknown {
                    parser.words = rest;
                }
                break;
            }
            if word == "--help" || word == "--help-all" {
                return Err(self.help(word == "--help-all"));
            }
            parser.words = rest;
            let known = match bytes.strip_prefix(b"--") {
                Some(name) => parser.long(name, no_abbreviations)?,
                None => parser.short(&bytes[1..])?,
            };
            if !known {
                parser.parsed.arguments.push(word.clone());
            }
        }
        parser.parsed.arguments.extend_from_slice(parser.words);
        Ok(parser.parsed)
    }

    fn names_are_unique(&self) -> bool {
        self.options.iter().enumerate().all(|(index, option)| {
            self.options[..index].iter().all(|other| {
                (option.short.is_none() || option.short != other.short)
                    && (option.long.is_none() || option.long != other.long)
            })
        })
    }

    /// A usage failure: `error: <text>` followed by the usage text on standard error.
    /// Commands call it for combinations they reject themselves.
    pub fn misuse(&self, text: Option<&[u8]>) -> Error {
        let mut out = Vec::new();
        if let Some(text) = text {
            out.extend_from_slice(b"error: ");
            out.extend_from_slice(text);
            out.push(b'\n');
        }
        out.extend_from_slice(self.usage_text(false).as_bytes());
        Error::Usage { text: out, requested: false }
    }

    fn help(&self, all: bool) -> Error {
        Error::Usage { text: self.usage_text(all).into_bytes(), requested: true }
    }

    fn usage_text(&self, all: bool) -> String {
        let mut out = String::new();
        let mut after_empty = false;
        for (index, usage) in self.usage.iter().enumerate() {
            after_empty |= usage.is_empty();
            for (number, line) in usage.split('\n').enumerate() {
                let lead = match (after_empty, number, index) {
                    (true, _, _) if line.is_empty() => "",
                    (true, _, _) => "    ",
                    (false, 0, 0) => "usage: ",
                    (false, 0, _) => "   or: ",
                    (false, _, _) => "       ",
                };
                out.push_str(lead);
                out.push_str(line);
                out.push('\n');
            }
        }
        let mut separated = false;
        for option in self.options {
            if option.group {
                out.push('\n');
                separated = true;
                if !option.help.is_empty() {
                    out.push_str(option.help);
                    out.push('\n');
                }
            } else if all || !option.hidden {
                if !separated {
                    out.push('\n');
                    separated = true;
                }
                self.describe(option, &mut out);
            }
        }
        out.push('\n');
        out
    }

    fn describe(&self, option: &Opt<Id>, out: &mut String) {
        let mut flag = String::from("    ");
        let mut positive = None;
        if let Some(short) = option.short {
            flag.push('-');
            flag.push(short);
        }
        if let Some(long) = option.long {
            if option.short.is_some() {
                flag.push_str(", ");
            }
            positive = long.strip_prefix("no-").filter(|_| option.negatable);
            let optional_no = if option.negatable && positive.is_none() { "[no-]" } else { "" };
            flag.push_str(&format!("--{optional_no}{long}"));
        }
        let literal = |text: &str| text.contains(['(', ')', '<', '>', '[', ']', '|']);
        let placeholder = |text: &str| if literal(text) { text.to_owned() } else { format!("<{text}>") };
        flag.push_str(&match option.argument {
            Argument::None => String::new(),
            Argument::Required(text) => format!(" {}", placeholder(text)),
            Argument::Optional(text) if option.long.is_some() => format!("[={}]", placeholder(text)),
            Argument::Optional(text) => format!("[{}]", placeholder(text)),
        });
        let row = |flag: &str, help: &str, out: &mut String| {
            let width = flag.chars().count();
            out.push_str(flag);
            if help.is_empty() {
                out.push('\n');
                return;
            }
            for (index, line) in help.split('\n').enumerate() {
                let used = if index == 0 { width } else { 0 };
                if used >= OPTION_COLUMN {
                    out.push('\n');
                }
                let pad = if used >= OPTION_COLUMN { OPTION_COLUMN } else { OPTION_COLUMN - used };
                out.extend(std::iter::repeat_n(' ', pad));
                out.push_str(line);
                out.push('\n');
            }
        };
        row(&flag, option.help, out);
        if let Some(positive) = positive
            && !self.options.iter().any(|other| other.long == Some(positive))
        {
            row(&format!("    --{positive}"), &format!("opposite of --no-{positive}"), out);
        }
    }

    fn look_up<'a>(&'a self, argument: &'a [u8]) -> Lookup<'a, Id> {
        let end = argument.iter().position(|&byte| byte == b'=');
        let (name, value) = match end {
            Some(end) => (&argument[..end], Some(&argument[end + 1..])),
            None => (argument, None),
        };
        let (stem, asked_negated, doubly) = match name.strip_prefix(b"no-") {
            Some(stem) => match stem.strip_prefix(b"no-") {
                Some(stem) => (stem, false, true),
                None => (stem, true, false),
            },
            None => (name, false, false),
        };
        let mut candidates: Vec<(&Opt<Id>, Spelling)> = Vec::new();
        for option in self.options {
            let Some(long) = option.long else { continue };
            let (base, is_no) = match long.strip_prefix("no-") {
                Some(base) => (base, true),
                None if doubly => continue,
                None => (long, false),
            };
            let spelling = |flip: bool| if flip { Spelling::Negated } else { Spelling::Long };
            if asked_negated != is_no && !option.negatable {
                continue;
            }
            if base.as_bytes() == stem {
                return Lookup::Match(option, spelling(asked_negated != is_no), value);
            }
            if self.rules.keep_unknown {
                continue;
            }
            if base.as_bytes().starts_with(stem) {
                candidates.push((option, spelling(asked_negated != is_no)));
            }
            if option.negatable && b"no-".starts_with(argument) {
                candidates.push((option, spelling(!is_no)));
            }
        }
        let spell = |(option, spelling): &(&Opt<Id>, Spelling)| {
            let no = if *spelling == Spelling::Negated { "no-" } else { "" };
            format!("--{no}{}", option.long.unwrap_or_default())
        };
        match &candidates[..] {
            [] => Lookup::Unknown,
            [(option, spelling)] => Lookup::Abbreviated(option, *spelling, value),
            [.., first, last] => Lookup::Ambiguous(spell(first), spell(last)),
        }
    }
}

struct Parser<'a, Id: 'static> {
    syntax: &'a Syntax<Id>,
    words: &'a [OsString],
    parsed: Parsed<Id>,
    /// The mode switch seen so far and how the user wrote it.
    mode: Option<(Id, String)>,
}

impl<Id: Copy + PartialEq> Parser<'_, Id> {
    fn long(&mut self, argument: &[u8], no_abbreviations: bool) -> Result<bool> {
        let syntax = self.syntax;
        let (option, spelling, value) = match syntax.look_up(argument) {
            Lookup::Match(option, spelling, value) => (option, spelling, value),
            Lookup::Unknown if syntax.rules.keep_unknown => return Ok(false),
            Lookup::Unknown => {
                return Err(syntax.misuse(Some(&message([
                    &"unknown option `" as _,
                    &argument as _,
                    &"'" as _,
                ]))));
            }
            Lookup::Abbreviated(..) | Lookup::Ambiguous(..) if no_abbreviations => {
                let name = argument.split(|&byte| byte == b'=').next().unwrap_or_default();
                return Err(Error::Fatal(message([
                    &"disallowed abbreviated or ambiguous option '" as _,
                    &name as _,
                    &"'" as _,
                ])));
            }
            Lookup::Ambiguous(one, other) => {
                return Err(syntax.misuse(Some(&message([
                    &"ambiguous option: " as _,
                    &argument as _,
                    &format!(" (could be {one} or {other})") as _,
                ]))));
            }
            Lookup::Abbreviated(option, spelling, value) => (option, spelling, value),
        };
        if value.is_some() && (spelling == Spelling::Negated || option.argument == Argument::None) {
            return Err(refuse(option, spelling, "takes no value"));
        }
        self.record(option, spelling, value)?;
        Ok(true)
    }

    /// Handles a bundle such as `-abc` or `-n5`.
    fn short(&mut self, bundle: &[u8]) -> Result<bool> {
        let syntax = self.syntax;
        let mut rest = bundle;
        while let Some((&letter, tail)) = rest.split_first() {
            let option = syntax.options.iter().find(|option| option.short == Some(letter as char));
            let Some(option) = option else {
                let first = rest.len() == bundle.len();
                if first || rest.len() + 1 == bundle.len() {
                    self.check_typo(bundle)?;
                }
                if letter == b'h' {
                    return Err(syntax.help(false));
                }
                if syntax.rules.keep_unknown {
                    if first {
                        return Ok(false);
                    }
                    let kept = [b"-", rest].concat();
                    self.parsed.arguments.push(OsString::from_vec(kept));
                    return Ok(true);
                }
                return Err(syntax.misuse(Some(&if letter.is_ascii() {
                    format!("unknown switch `{}'", letter as char).into_bytes()
                } else {
                    message([&"unknown non-ascii option in string: `-" as _, &bundle as _, &"'" as _])
                })));
            };
            if option.argument == Argument::None {
                self.record(option, Spelling::Short, None)?;
                rest = tail;
            } else {
                self.record(option, Spelling::Short, (!tail.is_empty()).then_some(tail))?;
                return Ok(true);
            }
        }
        Ok(true)
    }

    /// Catches `-amend` written for `--amend`.
    fn check_typo(&self, bundle: &[u8]) -> Result<()> {
        let names = || self.syntax.options.iter().filter_map(|option| option.long);
        let looks_long = bundle.len() >= 3
            && (bundle.starts_with(b"no-") || names().any(|long| long.as_bytes().starts_with(bundle)));
        if !looks_long {
            return Ok(());
        }
        let text = message([
            &"error: did you mean `--" as _,
            &bundle as _,
            &"` (with two dashes)?\n" as _,
        ]);
        Err(Error::Usage { text, requested: false })
    }

    fn record(&mut self, option: &Opt<Id>, spelling: Spelling, attached: Option<&[u8]>) -> Result<()> {
        let negated = spelling == Spelling::Negated;
        let value = match option.argument {
            _ if negated => None,
            Argument::None => None,
            Argument::Optional(_) => attached.map(|value| OsStr::from_bytes(value).to_owned()),
            Argument::Required(_) => match (attached, self.words.split_first()) {
                (Some(value), _) => Some(OsStr::from_bytes(value).to_owned()),
                (None, Some((next, rest))) => {
                    self.words = rest;
                    Some(next.clone())
                }
                (None, None) => return Err(refuse(option, spelling, "requires a value")),
            },
        };
        if option.mode {
            let equals = value.as_ref().map_or("", |_| if spelling == Spelling::Short { "" } else { "=" });
            let text = value.as_deref().map(OsStr::to_string_lossy).unwrap_or_default();
            let written = format!("{}{equals}{text}", dashed(option, spelling));
            match &self.mode {
                Some((id, other)) if *id != option.id => {
                    return Err(only_error(format!(
                        "options '{written}' and '{other}' cannot be used together"
                    )));
                }
                _ => self.mode = Some((option.id, written)),
            }
        }
        self.parsed.events.push(Event { id: option.id, negated, value });
        Ok(())
    }
}

fn dashed<Id>(option: &Opt<Id>, spelling: Spelling) -> String {
    match (spelling, option.short, option.long) {
        (Spelling::Short, Some(short), _) => format!("-{short}"),
        (Spelling::Negated, _, Some(long)) => format!("--no-{long}"),
        (_, _, long) => format!("--{}", long.unwrap_or_default()),
    }
}

fn named<Id>(option: &Opt<Id>, spelling: Spelling) -> String {
    match (spelling, option.short, option.long) {
        (Spelling::Short, Some(short), _) => format!("switch `{short}'"),
        (Spelling::Negated, _, Some(long)) => format!("option `no-{long}'"),
        (_, _, long) => format!("option `{}'", long.unwrap_or_default()),
    }
}

fn refuse<Id>(option: &Opt<Id>, spelling: Spelling, problem: &str) -> Error {
    only_error(format!("{} {problem}", named(option, spelling)))
}

/// Status 129 with one `error:` line and no usage text.
fn only_error(text: String) -> Error {
    Error::Usage { text: format!("error: {text}\n").into_bytes(), requested: false }
}

/// For the few commands that have no option table: `-h` or `--help-all` as the only argument
/// asks for the usage text. Upstream `show_usage_if_asked`.
#[allow(dead_code, reason = "available to every command without an option table")]
pub fn usage_if_asked(arguments: &[OsString], usage: &str) -> Result<()> {
    match arguments {
        [word] if word == "-h" || word == "--help-all" => {
            Err(Error::Usage { text: format!("usage: {usage}\n").into_bytes(), requested: true })
        }
        _ => Ok(()),
    }
}

/// The failure for a malformed command line of such a command. Upstream `usage`.
#[allow(dead_code, reason = "available to every command without an option table")]
pub fn usage(usage: &str) -> Error {
    Error::Usage { text: format!("usage: {usage}\n").into_bytes(), requested: false }
}

#[allow(dead_code, reason = "upstream OPT_INTEGER, available to every command")]
/// An option value read as upstream `OPT_INTEGER` does. `name` is `option \`depth'`.
pub fn integer(name: &str, value: &OsStr) -> Result<i64> {
    if value.is_empty() {
        return Err(only_error(format!("{name} expects a numerical value")));
    }
    config::parse_integer(value.as_bytes())
        .ok_or_else(|| only_error(format!("{name} expects an integer value with an optional k/m/g suffix")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Id {
        All,
        Message,
        Depth,
        NoCheck,
        List,
        Delete,
    }

    static SYNTAX: Syntax<Id> = Syntax {
        usage: &["git demo [<options>]", "git demo --list"],
        options: &[
            Opt::new(Id::All, "a", "all", "everything"),
            Opt::new(Id::Message, "m", "message", "text").takes("msg"),
            Opt::new(Id::Depth, "", "depth", "how far\nto go").may_take("n"),
            Opt::new(Id::NoCheck, "n", "no-check", "skip checks"),
            Opt::new(Id::List, "l", "list", "list").mode(),
            Opt::new(Id::Delete, "d", "delete", "delete").mode(),
        ],
        rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
    };

    fn parse(words: &[&str]) -> Result<Parsed<Id>> {
        let words: Vec<OsString> = words.iter().map(OsString::from).collect();
        SYNTAX.parse(&Environment::default(), &words)
    }

    fn events(words: &[&str]) -> Vec<(Id, bool, Option<String>)> {
        let text = |value: OsString| value.into_string().unwrap();
        let events = parse(words).unwrap().events;
        events.into_iter().map(|event| (event.id, event.negated, event.value.map(text))).collect()
    }

    fn failure(words: &[&str]) -> String {
        match parse(words).unwrap_err() {
            Error::Usage { text, .. } | Error::Fatal(text) => String::from_utf8(text).unwrap(),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn values_attach_or_follow_and_bundles_split() {
        let hi = Some("hi".to_owned());
        assert_eq!(events(&["-amhi"]), [(Id::All, false, None), (Id::Message, false, hi.clone())]);
        assert_eq!(events(&["--message", "hi"]), [(Id::Message, false, hi.clone())]);
        assert_eq!(events(&["--message=hi"]), [(Id::Message, false, hi)]);
        assert_eq!(events(&["--depth", "3"]), [(Id::Depth, false, None)]);
        assert_eq!(events(&["--depth=3"]), [(Id::Depth, false, Some("3".into()))]);
    }

    #[test]
    fn negation_works_in_both_directions() {
        assert_eq!(events(&["--no-all"]), [(Id::All, true, None)]);
        assert_eq!(events(&["--no-check"]), [(Id::NoCheck, false, None)]);
        assert_eq!(events(&["--check"]), [(Id::NoCheck, true, None)]);
        assert!(failure(&["--no-list"]).starts_with("error: unknown option `no-list'\nusage: git demo"));
        assert_eq!(failure(&["--no-all=1"]), "error: option `no-all' takes no value\n");
    }

    #[test]
    fn abbreviations_must_be_unique_and_can_be_disallowed() {
        assert_eq!(events(&["--mess=x"]), [(Id::Message, false, Some("x".into()))]);
        assert!(failure(&["--de"]).starts_with("error: ambiguous option: de (could be --depth or --delete)\n"));
        let mut strict = Environment::default();
        strict.set("GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS", "true");
        let error = SYNTAX.parse(&strict, &["--mess=x".into()]).unwrap_err();
        assert_eq!(error, Error::fatal("disallowed abbreviated or ambiguous option 'mess'"));
    }

    #[test]
    fn modes_exclude_each_other_but_may_repeat() {
        assert_eq!(events(&["-l", "--list"]).len(), 2);
        assert_eq!(failure(&["-l", "--delete"]), "error: options '--delete' and '-l' cannot be used together\n");
    }

    #[test]
    fn dashes_end_options_and_words_keep_their_order() {
        let parsed = parse(&["x", "-a", "y", "--", "-m"]).unwrap();
        assert_eq!(parsed.arguments, ["x", "y", "-m"]);
        assert_eq!(failure(&["-m"]), "error: switch `m' requires a value\n");
        assert_eq!(events(&["-all"]).len(), 3);
        assert_eq!(failure(&["-depth"]), "error: did you mean `--depth` (with two dashes)?\n");
    }

    #[test]
    fn usage_matches_the_upstream_layout() {
        let expected = "\
usage: git demo [<options>]
   or: git demo --list

    -a, --[no-]all        everything
    -m, --[no-]message <msg>
                          text
    --[no-]depth[=<n>]    how far
                          to go
    -n, --no-check        skip checks
    --check               opposite of --no-check
    -l, --list            list
    -d, --delete          delete

";
        assert_eq!(failure(&["-h"]), expected);
        assert_eq!(parse(&["-h"]).unwrap_err().status(), 0);
        assert_eq!(parse(&["--unknown"]).unwrap_err().status(), 129);
    }
}
