//! `git config`: read, filter and change settings.

use std::ffi::OsString;
use std::io;

use xgit_core::Result;
use xgit_core::odb::Notices;

use crate::context::Context;

mod change;
mod edit;
mod legacy;
mod location;
mod options;
mod show;
mod subcommands;

type Subcommand = fn(&mut Context<'_>, &Notices, &[OsString]) -> Result<u8>;

const SUBCOMMANDS: &[(&str, Subcommand)] = &[
    ("list", subcommands::list),
    ("get", subcommands::get),
    ("set", subcommands::set),
    ("unset", subcommands::unset),
    ("rename-section", subcommands::rename_section),
    ("remove-section", subcommands::remove_section),
    ("edit", subcommands::edit),
];

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let notices = Notices::default();
    let subcommand = arguments
        .split_first()
        .and_then(|(word, rest)| Some((SUBCOMMANDS.iter().find(|(name, _)| word == *name)?.1, rest)));
    let result = match subcommand {
        Some((run, rest)) => run(context, &notices, rest),
        None => legacy::run(context, &notices, arguments),
    };
    let _ = notices.write_to(&mut io::stderr().lock());
    result
}
