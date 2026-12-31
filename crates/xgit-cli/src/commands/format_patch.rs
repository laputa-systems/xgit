//! `git format-patch`: prepare patches for e-mail submission.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::format_patch::{self, Request};
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::Result;

use crate::context::Context;
use crate::options;

const USAGE: &str = "git format-patch [<options>] [<since> | <revision-range>]";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    options::usage_if_asked(arguments, USAGE)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let config = repository.config.clone();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
    let raw: Vec<Vec<u8>> = arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
    let request = Request {
        repository: &repository,
        environment: &context.environment,
        directory: &directory,
        refs: &refs,
        odb: &odb,
        names: &names,
        config: &config,
    };
    let output = format_patch::run(&request, &raw)?;
    context.write(&output)?;
    Ok(0)
}
