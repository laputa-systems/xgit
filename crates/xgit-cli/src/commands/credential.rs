use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::credential::{self, Credential, OpType};
use xgit_core::error::errno_text;
use xgit_core::odb::Notices;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git credential (fill|approve|reject)";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let config = context.config()?;
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() != 1 {
        return Err(usage(USAGE));
    }
    let operation = arguments[0].as_bytes();
    let mut credential = Credential::new();
    if operation == b"capability" {
        credential.set_all_capabilities(OpType::Initial);
        let mut output = Vec::new();
        credential::announce_capabilities(&credential, &mut output);
        context.write(&output)?;
        return Ok(0);
    }

    let notices = Notices::default();
    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
    let environment = context.environment.clone();
    let outcome = (|| -> Result<()> {
        if !credential::read(&mut credential, &input, OpType::Initial, &notices)? {
            return Err(Error::fatal("unable to read credential from stdin"));
        }
        match operation {
            b"fill" => {
                credential::fill(&mut credential, &environment, &config, &notices, false)?;
                credential.next_state();
                let mut output = Vec::new();
                credential::write(&credential, &mut output, OpType::Response)?;
                context.write(&output)
            }
            b"approve" => {
                credential.set_all_capabilities(OpType::Helper);
                credential::approve(&mut credential, &environment, &config, &notices)
            }
            b"reject" => {
                credential.set_all_capabilities(OpType::Helper);
                credential::reject(&mut credential, &environment, &config, &notices)
            }
            _ => Err(usage(USAGE)),
        }
    })();
    let _ = notices.write_to(&mut std::io::stderr().lock());
    outcome.map(|()| 0)
}
