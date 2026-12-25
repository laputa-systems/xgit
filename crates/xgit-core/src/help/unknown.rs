//! What `git help --exclude-guides <word>` and a mistyped command do. Ported from upstream
//! `help_unknown_cmd` in `help.c`.

use std::io::IsTerminal as _;
use std::path::Path;
use std::time::Duration;

use crate::config::{Config, parse_integer};
use crate::environment::Environment;
use crate::error::message;
use crate::help::{COMMON_MASK, alias, levenshtein, lists, table};
use crate::{Error, Result};

const SIMILARITY_FLOOR: i32 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Autocorrect {
    Never,
    Show,
    Immediate,
    Prompt,
    Delay(i32),
}

/// What the caller should do after the message has been written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// Print `stderr` and exit with status 1.
    Exit { stderr: Vec<u8> },
    /// Print `stderr` and continue with `command`, which the user meant.
    Assumed { stderr: Vec<u8>, command: Vec<u8> },
}

fn bool_word(value: &[u8]) -> Option<bool> {
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") {
        Some(true)
    } else if value.is_empty() || is("false") || is("no") || is("off") {
        Some(false)
    } else {
        None
    }
}

fn parse_autocorrect(value: &[u8]) -> Result<Autocorrect> {
    match bool_word(value) {
        Some(true) => return Ok(Autocorrect::Immediate),
        Some(false) => return Ok(Autocorrect::Show),
        None => {}
    }
    match value {
        b"prompt" => return Ok(Autocorrect::Prompt),
        b"never" => return Ok(Autocorrect::Never),
        b"immediate" => return Ok(Autocorrect::Immediate),
        b"show" => return Ok(Autocorrect::Show),
        _ => {}
    }
    let Some(number) = parse_integer(value) else {
        let text = message([
            &"bad numeric config value '" as _,
            &value as _,
            &"' for 'help.autocorrect': invalid unit" as _,
        ]);
        return Err(Error::fatal(text));
    };
    let number = i32::try_from(number).map_err(|_| {
        let text = message([
            &"bad numeric config value '" as _,
            &value as _,
            &"' for 'help.autocorrect': out of range" as _,
        ]);
        Error::fatal(text)
    })?;
    Ok(match number {
        i32::MIN..=-1 | 1 => Autocorrect::Immediate,
        0 => Autocorrect::Show,
        delay => Autocorrect::Delay(delay),
    })
}

fn autocorrect(config: &Config) -> Result<Autocorrect> {
    let mut setting = Autocorrect::Show;
    for entry in config.entries() {
        if entry.key == b"help.autocorrect" {
            let Some(value) = entry.value.as_deref() else {
                let text = message([&"missing value for 'help.autocorrect'" as _]);
                return Err(Error::failed(text));
            };
            setting = parse_autocorrect(value)?;
        }
    }
    Ok(setting)
}

fn common_names() -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = table::COMMANDS
        .iter()
        .filter(|command| command.category & COMMON_MASK != 0)
        .map(|command| lists::drop_prefix(command).as_bytes().to_vec())
        .collect();
    names.sort();
    names
}

fn bad_interpreter(command: &[u8]) -> Error {
    Error::fatal(message([
        &"'" as _,
        &command as _,
        &"' appears to be a git command, but we were not\nable to execute it. Maybe git-" as _,
        &command as _,
        &" is broken?" as _,
    ]))
}

pub fn unknown_command(
    environment: &Environment,
    directory: &Path,
    exec_path: Option<&Path>,
    command: &[u8],
) -> Result<Unknown> {
    let config = Config::load_early(environment, directory)?;
    let mut setting = autocorrect(&config)?;
    if setting == Autocorrect::Prompt
        && (!std::io::stdin().is_terminal() || !std::io::stderr().is_terminal())
    {
        setting = Autocorrect::Never;
    }
    if setting == Autocorrect::Never {
        return Ok(Unknown::Exit {
            stderr: message([
                &"git: '" as _,
                &command as _,
                &"' is not a git command. See 'git --help'.\n" as _,
            ]),
        });
    }

    let commands = lists::load_command_list(environment, exec_path, b"git-");
    let mut names: Vec<Vec<u8>> = commands.main;
    names.extend(alias::names(&config));
    names.extend(commands.other);
    names.sort();
    names.dedup();
    if names.is_empty() {
        return Err(Error::fatal("Uh oh. Your system reports no Git commands at all."));
    }

    let common = common_names();
    let mut scored: Vec<(Vec<u8>, i32)> = Vec::with_capacity(names.len());
    for name in names {
        if name == command {
            return Err(bad_interpreter(command));
        }
        let is_common = common.binary_search(&name).is_ok();
        if is_common && name.starts_with(command) {
            scored.push((name, 0));
            continue;
        }
        let distance = levenshtein::distance(command, &name, 0, 2, 1, 3) + 1;
        scored.push((name, distance));
    }
    scored.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));

    let prefix = scored.iter().take_while(|(_, len)| *len == 0).count();
    let mut count = prefix;
    let best_similarity = if scored.len() <= count {
        SIMILARITY_FLOOR + 1
    } else {
        let best = scored[count].1;
        count += 1;
        while count < scored.len() && scored[count].1 == best {
            count += 1;
        }
        best
    };

    let mut stderr = Vec::new();
    if setting != Autocorrect::Show && count == 1 && best_similarity < SIMILARITY_FLOOR {
        let assumed = scored[0].0.clone();
        stderr.extend_from_slice(&message([
            &"WARNING: You called a Git command named '" as _,
            &command as _,
            &"', which does not exist.\n" as _,
        ]));
        match setting {
            Autocorrect::Immediate => stderr.extend_from_slice(&message([
                &"Continuing under the assumption that you meant '" as _,
                &assumed as _,
                &"'.\n" as _,
            ])),
            Autocorrect::Prompt => {
                return Err(Error::unsupported("asking to autocorrect an unknown command"));
            }
            Autocorrect::Delay(delay) => {
                stderr.extend_from_slice(&message([
                    &format!(
                        "Continuing in {:.1} seconds, assuming that you meant '",
                        f64::from(delay) / 10.0
                    ) as _,
                    &assumed as _,
                    &"'.\n" as _,
                ]));
                std::thread::sleep(Duration::from_millis(u64::try_from(delay * 100).unwrap_or(0)));
            }
            Autocorrect::Never | Autocorrect::Show => {}
        }
        return Ok(Unknown::Assumed { stderr, command: assumed });
    }

    stderr.extend_from_slice(&message([
        &"git: '" as _,
        &command as _,
        &"' is not a git command. See 'git --help'.\n" as _,
    ]));
    if best_similarity < SIMILARITY_FLOOR {
        let heading = if count == 1 {
            "\nThe most similar command is\n"
        } else {
            "\nThe most similar commands are\n"
        };
        stderr.extend_from_slice(heading.as_bytes());
        for (name, _) in scored.iter().take(count) {
            stderr.push(b'\t');
            stderr.extend_from_slice(name);
            stderr.push(b'\n');
        }
    }
    Ok(Unknown::Exit { stderr })
}
