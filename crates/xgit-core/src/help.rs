//! `git help`: the command lists, configuration names, aliases and documentation page names
//! of upstream `help.c` and `builtin/help.c`.

mod alias;
mod builtins;
mod config;
mod levenshtein;
mod lists;
mod table;
mod unknown;
mod usage;
mod width;

use std::path::Path;

use crate::column::{self, Colopts, Options as ColumnOptions};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result};

#[doc(inline)]
pub use alias::Alias;
#[doc(inline)]
pub use config::Listing;
#[doc(inline)]
pub use lists::{
    CommandNames, is_builtin, is_git_command, list_all_main_cmds, list_all_other_cmds,
    list_cmds_by_category, list_cmds_by_config, load_command_list, parseopt_commands,
    deprecated_commands, builtin_commands, find_in_path,
};
#[doc(inline)]
pub use unknown::{Unknown, unknown_command};
#[doc(inline)]
pub use usage::{HelpKind, HelpOutput, UnimplementedUsage, unimplemented_usage};

/// Upstream `git_usage_string`.
pub const USAGE: &str = "\
git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [--exec-path[=<path>]] [--html-path] [--man-path] [--info-path]
           [-p | --paginate | -P | --no-pager] [--no-replace-objects] [--no-lazy-fetch]
           [--no-optional-locks] [--no-advice] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] [--namespace=<name>] [--config-env=<name>=<envvar>]
           <command> [<args>]";

/// Upstream `git_more_info_string`.
pub const MORE_INFO: &str = "\
'git help -a' and 'git help -g' list available subcommands and some
concept guides. See 'git help <command>' or 'git help <concept>'
to read about a specific subcommand or concept.
See 'git help git' for an overview of the system.";

/// The help output format chosen by options and `help.format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Man,
    Info,
    Web,
}

pub fn parse_format(value: &[u8]) -> Result<Format> {
    match value {
        b"man" => Ok(Format::Man),
        b"info" => Ok(Format::Info),
        b"web" | b"html" => Ok(Format::Web),
        _ => Err(Error::fatal(message([&"unrecognized help format '" as _, &value as _, &"'" as _]))),
    }
}

#[derive(Clone, Copy)]
struct Category {
    category: u32,
    description: &'static str,
}

const COMMON_CATEGORIES: &[Category] = &[
    Category {
        category: table::CAT_INIT,
        description: "start a working area (see also: git help tutorial)",
    },
    Category {
        category: table::CAT_WORKTREE,
        description: "work on the current change (see also: git help everyday)",
    },
    Category {
        category: table::CAT_INFO,
        description: "examine the history and state (see also: git help revisions)",
    },
    Category { category: table::CAT_HISTORY, description: "grow, mark and tweak your common history" },
    Category {
        category: table::CAT_REMOTE,
        description: "collaborate (see also: git help workflows)",
    },
];

pub(super) const COMMON_MASK: u32 = table::CAT_INIT
    | table::CAT_WORKTREE
    | table::CAT_INFO
    | table::CAT_HISTORY
    | table::CAT_REMOTE;

const MAIN_CATEGORIES: &[Category] = &[
    Category { category: table::CAT_MAINPORCELAIN, description: "Main Porcelain Commands" },
    Category {
        category: table::CAT_ANCILLARYMANIPULATORS,
        description: "Ancillary Commands / Manipulators",
    },
    Category {
        category: table::CAT_ANCILLARYINTERROGATORS,
        description: "Ancillary Commands / Interrogators",
    },
    Category { category: table::CAT_FOREIGNSCMINTERFACE, description: "Interacting with Others" },
    Category {
        category: table::CAT_PLUMBINGMANIPULATORS,
        description: "Low-level Commands / Manipulators",
    },
    Category {
        category: table::CAT_PLUMBINGINTERROGATORS,
        description: "Low-level Commands / Interrogators",
    },
    Category {
        category: table::CAT_SYNCHINGREPOSITORIES,
        description: "Low-level Commands / Syncing Repositories",
    },
    Category { category: table::CAT_PUREHELPERS, description: "Low-level Commands / Internal Helpers" },
    Category {
        category: table::CAT_USERINTERFACES,
        description: "User-facing repository, command and file interfaces",
    },
    Category {
        category: table::CAT_DEVELOPERINTERFACES,
        description: "Developer-facing file formats, protocols and other interfaces",
    },
];

fn usage(out: &mut Vec<u8>) {
    out.extend_from_slice(b"usage: ");
    out.extend_from_slice(USAGE.as_bytes());
    out.extend_from_slice(b"\n\n");
}

fn print_cmd_by_category(categories: &[Category]) -> (Vec<u8>, usize) {
    let mask = categories.iter().fold(0, |mask, category| mask | category.category);
    let mut commands: Vec<(&'static str, &'static str, u32)> = table::COMMANDS
        .iter()
        .filter(|command| command.category & mask != 0)
        .map(|command| {
            (lists::drop_prefix(command), command.help, command.category)
        })
        .collect();
    let longest = commands.iter().map(|(name, _, _)| name.len()).max().unwrap_or(0);
    commands.sort_by(|left, right| left.0.cmp(right.0));
    let mut out = Vec::new();
    for (index, category) in categories.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(category.description.as_bytes());
        out.push(b'\n');
        for (name, help, bits) in &commands {
            if bits & category.category == 0 {
                continue;
            }
            out.extend_from_slice(b"   ");
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b"   ");
            let width = width::strwidth(name.as_bytes());
            if longest > width {
                out.extend(std::iter::repeat_n(b' ', longest - width));
            }
            out.extend_from_slice(help.as_bytes());
            out.push(b'\n');
        }
    }
    (out, longest)
}

/// `git help` with no arguments, and the tail of the command overview printed by bare `git`.
pub fn common_help() -> Vec<u8> {
    let mut out = Vec::new();
    usage(&mut out);
    out.extend_from_slice(b"These are common Git commands used in various situations:\n\n");
    let (list, _) = print_cmd_by_category(COMMON_CATEGORIES);
    out.extend_from_slice(&list);
    out.push(b'\n');
    out.extend_from_slice(MORE_INFO.as_bytes());
    out.push(b'\n');
    out
}

pub fn guides_help() -> Vec<u8> {
    let guides = [Category {
        category: table::CAT_GUIDE,
        description: "The Git concept guides are:",
    }];
    let (mut out, _) = print_cmd_by_category(&guides);
    out.push(b'\n');
    out.extend_from_slice(MORE_INFO.as_bytes());
    out.push(b'\n');
    out
}

pub fn user_interfaces_help() -> Vec<u8> {
    let categories = [Category {
        category: table::CAT_USERINTERFACES,
        description: "User-facing repository, command and file interfaces:",
    }];
    let (mut out, _) = print_cmd_by_category(&categories);
    out.push(b'\n');
    out
}

pub fn developer_interfaces_help() -> Vec<u8> {
    let categories = [Category {
        category: table::CAT_DEVELOPERINTERFACES,
        description: "File formats, protocols and other developer interfaces:",
    }];
    let (mut out, _) = print_cmd_by_category(&categories);
    out.push(b'\n');
    out
}

fn print_aliases(out: &mut Vec<u8>, aliases: &[Alias], mut longest: usize) {
    for alias in aliases {
        let width = width::strwidth(&alias.name);
        if longest < width {
            longest = width;
        }
    }
    for alias in aliases {
        out.extend_from_slice(b"   ");
        out.extend_from_slice(&alias.name);
        out.extend_from_slice(b"   ");
        let width = width::strwidth(&alias.name);
        if longest > width {
            out.extend(std::iter::repeat_n(b' ', longest - width));
        }
        out.extend_from_slice(&alias.value);
        out.push(b'\n');
    }
}

/// `git help -a` with descriptions.
pub fn all_commands_help(
    config: &Config,
    environment: &Environment,
    exec_path: Option<&Path>,
    show_external_commands: bool,
    show_aliases: bool,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(b"See 'git help <command>' to read about a specific subcommand\n\n");
    let (list, longest) = print_cmd_by_category(MAIN_CATEGORIES);
    out.extend_from_slice(&list);
    if show_external_commands {
        let others = list_all_other_cmds(environment, exec_path);
        if !others.is_empty() {
            out.extend_from_slice(b"\nExternal commands\n");
            for name in others {
                out.extend_from_slice(b"   ");
                out.extend_from_slice(&name);
                out.push(b'\n');
            }
        }
    }
    if show_aliases {
        let mut aliases = alias::list(config)?;
        aliases.sort_by(|left, right| left.name.cmp(&right.name));
        if !aliases.is_empty() {
            out.extend_from_slice(b"\nCommand aliases\n");
            print_aliases(&mut out, &aliases, longest);
        }
    }
    Ok(out)
}

fn pretty_print_cmdnames(
    environment: &Environment,
    names: &[Vec<u8>],
    colopts: Colopts,
) -> Result<Vec<u8>> {
    let options = ColumnOptions { width: 0, padding: 2, indent: b"  ", nl: b"\n" };
    column::print_columns(environment, names, colopts, &options)
}

/// `git help -a --no-verbose` up to the trailing more-information text.
fn list_commands(
    environment: &Environment,
    config: &Config,
    exec_path: Option<&Path>,
    names: &CommandNames,
) -> Result<Vec<u8>> {
    let mut colopts = Colopts::from_config(config, Some(b"help"))?;
    colopts.parseopt(None, false)?;
    colopts.finalize(environment, Some(true))?;
    let mut out = Vec::new();
    if !names.main.is_empty() {
        out.extend_from_slice(b"available git commands in '");
        if let Some(exec_path) = exec_path {
            use std::os::unix::ffi::OsStrExt as _;
            out.extend_from_slice(exec_path.as_os_str().as_bytes());
        }
        out.extend_from_slice(b"'\n\n");
        out.extend_from_slice(&pretty_print_cmdnames(environment, &names.main, colopts)?);
        out.push(b'\n');
    }
    if !names.other.is_empty() {
        out.extend_from_slice(b"git commands available from elsewhere on your $PATH\n\n");
        out.extend_from_slice(&pretty_print_cmdnames(environment, &names.other, colopts)?);
        out.push(b'\n');
    }
    Ok(out)
}

/// `git help -a --no-verbose`, including the common help that upstream prints after it.
pub fn all_commands_no_verbose(
    environment: &Environment,
    config: &Config,
    exec_path: Option<&Path>,
) -> Result<Vec<u8>> {
    let names = load_command_list(environment, exec_path, b"git-");
    let mut out = Vec::new();
    usage(&mut out);
    out.extend_from_slice(&list_commands(environment, config, exec_path, &names)?);
    out.extend_from_slice(MORE_INFO.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(&common_help());
    Ok(out)
}

pub fn config_listing(kind: Listing) -> Vec<u8> {
    config::listing(kind)
}

/// A path under the installation prefix, as upstream `system_path`.
pub fn installation_path(rest: &str) -> Result<Vec<u8>> {
    crate::config::installation_path(rest.as_bytes())
}

pub fn list_aliases(config: &Config) -> Result<Vec<Alias>> {
    alias::list(config)
}

pub fn alias_lookup(config: &Config, name: &[u8]) -> Result<Option<Vec<u8>>> {
    alias::lookup(config, name)
}

/// `git help --aliases-for-completion`: each alias name, newline, value and a NUL.
pub fn aliases_for_completion(config: &Config) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for alias in alias::list(config)? {
        out.extend_from_slice(&alias.name);
        out.push(b'\n');
        out.extend_from_slice(&alias.value);
        out.push(0);
    }
    Ok(out)
}

/// Upstream `cmd_to_page`: the manual page that documents `command`.
pub fn page_name(
    command: &[u8],
    environment: &Environment,
    exec_path: Option<&Path>,
) -> Vec<u8> {
    if command.starts_with(b"git") {
        return command.to_vec();
    }
    if is_git_command(command, environment, exec_path) {
        return [b"git-".as_slice(), command].concat();
    }
    if command == b"scalar" {
        return command.to_vec();
    }
    [b"git".as_slice(), command].concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Environment;

    fn text(bytes: Vec<u8>) -> String {
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn common_guides_and_interfaces_match_upstream_spacing() {
        let common = text(common_help());
        assert!(common.starts_with("usage: git ["));
        assert!(common.contains("\n   clone      Clone a repository into a new directory\n"));
        assert!(common.contains("\n   backfill   Download missing objects in a partial clone\n"));
        assert!(common.ends_with("See 'git help git' for an overview of the system.\n"));
        let guides = text(guides_help());
        assert!(guides.starts_with("The Git concept guides are:\n"));
        assert!(guides.contains("\n   everyday           A useful minimum set of commands for Everyday Git\n"));
        assert!(guides.contains("\n   tutorial           Introduction to Git for beginners\n"));
        let interfaces = text(user_interfaces_help());
        assert!(interfaces.contains("\n   attributes          Defining attributes per path\n"));
        assert!(interfaces.contains("\n   mailmap             Map author/committer names and/or E-Mail addresses\n"));
        assert!(interfaces.ends_with("\n\n"));
    }

    #[test]
    fn config_listing_transforms_placeholders_like_upstream() {
        let human = text(config_listing(Listing::Human));
        assert_eq!(human.lines().count(), 1019);
        assert!(human.lines().any(|line| line == "alias.*.command"));
        assert!(human.lines().any(|line| line == "advice.addEmptyPathspec"));
        let vars = text(config_listing(Listing::Vars));
        assert_eq!(vars.lines().count(), 939);
        assert!(vars.lines().all(|line| !line.contains('*') && !line.contains('<')));
        let sections = text(config_listing(Listing::Sections));
        assert_eq!(sections.lines().count(), 103);
        assert_eq!(sections.lines().next(), Some("add"));
        assert!(sections.lines().all(|line| !line.contains('.')));
    }

    #[test]
    fn page_names_follow_commands_guides_and_scalar() {
        let environment = Environment::default();
        assert_eq!(page_name(b"status", &environment, None), b"git-status");
        assert_eq!(page_name(b"revisions", &environment, None), b"gitrevisions");
        assert_eq!(page_name(b"gitrevisions", &environment, None), b"gitrevisions");
        assert_eq!(page_name(b"git", &environment, None), b"git");
        assert_eq!(page_name(b"scalar", &environment, None), b"scalar");
    }

    #[test]
    fn aliases_are_listed_and_looked_up_case_insensitively() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.push_config(b"alias.lgf", Some(b"log --format=%s"));
        environment.push_config(b"alias.simple.listed", Some(b"!echo test"));
        let config = Config::load(&environment, None).unwrap();
        let aliases = list_aliases(&config).unwrap();
        assert_eq!(
            aliases,
            [
                Alias { name: b"lgf".to_vec(), value: b"log --format=%s".to_vec() },
                Alias { name: b"simple.listed".to_vec(), value: b"!echo test".to_vec() },
            ]
        );
        assert_eq!(alias_lookup(&config, b"LGF").unwrap(), Some(b"log --format=%s".to_vec()));
        assert_eq!(alias_lookup(&config, b"simple.listed").unwrap(), Some(b"!echo test".to_vec()));
        assert_eq!(
            aliases_for_completion(&config).unwrap(),
            b"lgf\nlog --format=%s\0simple.listed\n!echo test\0".to_vec()
        );
    }

    #[test]
    fn builtin_lists_follow_upstream_tables() {
        let deprecated: Vec<String> = deprecated_commands().into_iter().map(text).collect();
        if crate::BREAKING_CHANGES {
            assert!(deprecated.is_empty());
        } else {
            assert_eq!(deprecated, ["pack-redundant", "whatchanged"]);
        }
        let builtins: Vec<String> = builtin_commands().into_iter().map(text).collect();
        assert_eq!(builtins.len(), if crate::BREAKING_CHANGES { 147 } else { 149 });
        assert!(builtins.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(builtins.contains(&"help".to_owned()));
        assert!(builtins.contains(&"pickaxe".to_owned()));
        assert_eq!(builtins.contains(&"pack-redundant".to_owned()), !crate::BREAKING_CHANGES);
        let parseopt: Vec<String> = parseopt_commands().into_iter().map(text).collect();
        assert!(parseopt.contains(&"add".to_owned()));
        assert!(!parseopt.contains(&"diff".to_owned()));
        assert!(!parseopt.contains(&"check-ref-format".to_owned()));
        assert!(!parseopt.contains(&"rev-parse".to_owned()));
        assert_eq!(parseopt.len(), if crate::BREAKING_CHANGES { 123 } else { 124 });
    }

    #[test]
    fn main_commands_include_installed_helpers_sorted() {
        let environment = Environment::default();
        let main = list_all_main_cmds(&environment, None);
        let names: Vec<String> = main.into_iter().map(text).collect();
        assert_eq!(names.len(), if crate::BREAKING_CHANGES { 176 } else { 178 });
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(names.contains(&"filter-branch".to_owned()));
        assert!(names.contains(&"status".to_owned()));
        assert!(!names.contains(&"scalar".to_owned()));
    }

    #[test]
    fn completion_commands_edits_sorted_list_like_upstream() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        let config = Config::load(&environment, None).unwrap();
        let mut list = vec![b"b".to_vec(), b"a".to_vec(), b"a".to_vec()];
        list_cmds_by_config(&mut list, &config).unwrap();
        assert_eq!(list, vec![b"b".to_vec(), b"a".to_vec(), b"a".to_vec()]);
        environment.push_config(b"completion.commands", Some(b"c -a"));
        let config = Config::load(&environment, None).unwrap();
        let mut list = vec![b"b".to_vec(), b"a".to_vec(), b"a".to_vec(), b"c".to_vec()];
        list_cmds_by_config(&mut list, &config).unwrap();
        let names: Vec<&[u8]> = list.iter().map(Vec::as_slice).collect();
        assert_eq!(names, vec![&b"b"[..], &b"c"[..]]);
    }

    #[test]
    fn unknown_guides_command_suggests_nothing() {
        let mut environment = Environment::default();
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        environment.set("PATH", "");
        let result = unknown_command(&environment, Path::new("/"), None, b"revisions").unwrap();
        assert_eq!(
            result,
            Unknown::Exit {
                stderr: b"git: 'revisions' is not a git command. See 'git --help'.\n".to_vec()
            }
        );
    }
}
