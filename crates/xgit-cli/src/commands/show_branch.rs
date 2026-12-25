//! `git show-branch`: show branches and the commits that belong to them.
//!
//! Command line and configuration follow upstream `builtin/show-branch.c`; the walk and
//! output live in [`xgit_core::show_branch`].

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::color::ColorBool;
use xgit_core::date;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::show_branch::{self, Options as ShowOptions};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax, small_integer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    All,
    Remotes,
    Color,
    More,
    List,
    NoName,
    Current,
    Sha1Name,
    MergeBase,
    Independent,
    TopoOrder,
    Topics,
    Sparse,
    DateOrder,
    Reflog,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git show-branch [-a | --all] [-r | --remotes] [--topo-order | --date-order]\n                [--current] [--color[=<when>] | --no-color] [--sparse]\n                [--more=<n> | --list | --independent | --merge-base]\n                [--no-name | --sha1-name] [--topics]\n                [(<rev> | <glob>)...]",
        "git show-branch (-g | --reflog)[=<n>[,<base>]] [--list] [<ref>]",
    ],
    options: &[
        Opt::new(Id::All, "a", "all", "show remote-tracking and local branches"),
        Opt::new(Id::Remotes, "r", "remotes", "show remote-tracking branches"),
        Opt::new(Id::Color, "", "color", "color '*!+-' corresponding to the branch").may_take("when"),
        Opt::new(Id::More, "", "more", "show <n> more commits after the common ancestor").may_take("n"),
        Opt::new(Id::List, "", "list", "synonym to more=-1"),
        Opt::new(Id::NoName, "", "no-name", "suppress naming strings"),
        Opt::new(Id::Current, "", "current", "include the current branch"),
        Opt::new(Id::Sha1Name, "", "sha1-name", "name commits with their object names"),
        Opt::new(Id::MergeBase, "", "merge-base", "show possible merge bases"),
        Opt::new(Id::Independent, "", "independent", "show refs unreachable from any other ref"),
        Opt::new(Id::TopoOrder, "", "topo-order", "show commits in topological order").no_negation(),
        Opt::new(Id::Topics, "", "topics", "show only commits not on the first branch"),
        Opt::new(Id::Sparse, "", "sparse", "show merges reachable from only one tip"),
        Opt::new(Id::DateOrder, "", "date-order", "topologically sort, maintaining date order where possible")
            .no_negation(),
        Opt::new(Id::Reflog, "g", "reflog", "show <n> most recent ref-log entries starting at base")
            .may_take("<n>[,<base>]")
            .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let help = matches!(arguments, [word] if word == "-h" || word == "--help-all");
    let repository = if help { None } else { Some(context.repository()?) };
    let config = match &repository {
        Some(repository) => repository.config.clone(),
        None => context.config()?,
    };
    let mut default_values: Vec<OsString> = Vec::new();
    let mut config_notices: Vec<Vec<u8>> = Vec::new();
    let mut color_ui: Option<ColorBool> = None;
    let mut color_showbranch: Option<ColorBool> = None;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"showbranch.default" => match &entry.value {
                Some(value) => default_values.push(OsString::from_vec(value.clone())),
                None => {
                    config_notices.push(b"missing value for 'showbranch.default'".to_vec());
                }
            },
            b"color.showbranch" => color_showbranch = Some(ColorBool::from_entry(entry)?),
            b"color.ui" => color_ui = Some(ColorBool::from_entry(entry)?),
            _ => {}
        }
    }
    let words: &[OsString] =
        if arguments.is_empty() && !default_values.is_empty() { &default_values } else { arguments };
    let parsed = SYNTAX.parse(&context.environment, words)?;
    let mut all_heads = false;
    let mut all_remotes = false;
    let mut color: Option<ColorBool> = None;
    let mut extra = 0_i32;
    let mut no_name = false;
    let mut with_current = false;
    let mut sha1_name = false;
    let mut merge_base = false;
    let mut independent = false;
    let mut date_order = false;
    let mut topics = false;
    let mut sparse = false;
    let mut reflog = 0_i32;
    let mut reflog_base: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::All => all_heads = !event.negated,
            Id::Remotes => all_remotes = !event.negated,
            Id::Color => {
                if event.negated {
                    color = Some(ColorBool::Never);
                } else {
                    match event.value.as_deref() {
                        None => color = Some(ColorBool::Always),
                        Some(value) => match ColorBool::from_name(value.as_bytes()) {
                            Some(when) => color = Some(when),
                            None => {
                                return Err(Error::Usage {
                                    text: b"error: option `color' expects \"always\", \"auto\", or \"never\"\n"
                                        .to_vec(),
                                    requested: false,
                                });
                            }
                        },
                    }
                }
            }
            Id::More => {
                if event.negated {
                    extra = 0;
                } else {
                    extra = match event.value.as_deref() {
                        None => 1,
                        Some(value) => small_integer("option `more'", Some(value))?,
                    };
                }
            }
            Id::List => extra = if event.negated { 0 } else { -1 },
            Id::NoName => no_name = !event.negated,
            Id::Current => with_current = !event.negated,
            Id::Sha1Name => sha1_name = !event.negated,
            Id::MergeBase => merge_base = !event.negated,
            Id::Independent => independent = !event.negated,
            Id::TopoOrder => date_order = false,
            Id::DateOrder => date_order = true,
            Id::Topics => topics = !event.negated,
            Id::Sparse => sparse = !event.negated,
            Id::Reflog => {
                let (count, base) = show_branch::reflog_parameter(
                    event.value.as_deref().map(|value| value.as_bytes()),
                )?;
                reflog = count;
                reflog_base = base;
            }
        }
    }
    if all_heads {
        all_remotes = true;
    }
    if extra != 0 || reflog != 0 {
        if independent || merge_base {
            return Err(SYNTAX.misuse(None));
        }
        if reflog != 0 && (extra > 0 || all_heads || all_remotes) {
            return Err(Error::fatal(
                "options '--reflog' and '--all/--remotes/--independent/--merge-base' cannot be used together",
            ));
        }
    }
    if with_current && reflog != 0 {
        return Err(Error::fatal(
            "options '--reflog' and '--current' cannot be used together",
        ));
    }
    if config.get("i18n.logoutputencoding").is_some() {
        return Err(Error::unsupported("i18n.logOutputEncoding"));
    }
    let color_bool = color.or(color_showbranch).unwrap_or(color_ui.unwrap_or(ColorBool::Auto));
    let colored =
        color_bool.wants_color(&context.environment, std::io::stdout().is_terminal())?;
    let rev_arguments: Vec<Vec<u8>> =
        parsed.arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
    let options = ShowOptions {
        all_heads,
        all_remotes,
        extra,
        no_name,
        with_current,
        sha1_name,
        merge_base,
        independent,
        date_order,
        topics,
        sparse,
        reflog,
        reflog_base,
        colored,
        arguments: rev_arguments,
    };
    let repository = match repository {
        Some(repository) => repository,
        None => context.repository()?,
    };
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    for notice in config_notices {
        refs.notices().error(notice);
    }
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, directory, &refs, &odb);
    let now = date::now(environment);
    let result = match show_branch::run(&options, &refs, &odb, &names, now) {
        Ok((status, bytes)) => {
            out.write_all(&bytes).map_err(|error| crate::context::write_error(&error)).map(|()| status)
        }
        Err(error) => Err(error),
    };
    let _ = refs.notices().write_to(&mut std::io::stderr().lock());
    result
}
