use std::ffi::OsString;
use std::io::Read as _;

use xgit_core::config::Config;
use xgit_core::error::errno_text;
use xgit_core::{Error, Result, stripspace};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    StripComments,
    CommentLines,
}

static SYNTAX: Syntax<Mode> = Syntax {
    usage: &["git stripspace [-s | --strip-comments]", "git stripspace [-c | --comment-lines]"],
    options: &[
        Opt::new(
            Mode::StripComments,
            "s",
            "strip-comments",
            "skip and remove all lines starting with comment character",
        )
        .mode(),
        Opt::new(
            Mode::CommentLines,
            "c",
            "comment-lines",
            "prepend comment character and space to each line",
        )
        .mode(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let mode = parsed.events.last().map(|event| event.id);
    let marker = match mode {
        Some(_) => comment_marker(&context.config()?)?,
        None => Vec::new(),
    };
    let mut text = Vec::new();
    std::io::stdin()
        .read_to_end(&mut text)
        .map_err(|e| Error::fatal(format!("could not read the input: {}", errno_text(&e))))?;
    let output = match mode {
        None => stripspace::strip(&text, None),
        Some(Mode::StripComments) => stripspace::strip(&text, Some(&marker)),
        Some(Mode::CommentLines) => stripspace::comment(&text, &marker),
    };
    context.write(&output)?;
    Ok(0)
}

/// `core.commentChar` and its alias `core.commentString`; the later setting wins.
fn comment_marker(config: &Config) -> Result<Vec<u8>> {
    let names = [&b"core.commentchar"[..], b"core.commentstring"];
    let mut marker = b"#".to_vec();
    for entry in config.entries().iter().filter(|entry| names.contains(&entry.key.as_slice())) {
        let value = entry.string()?;
        let name = String::from_utf8_lossy(&entry.key);
        if value.is_empty() {
            return Err(Error::fatal(format!("{name} must have at least one character")));
        }
        if value.contains(&b'\n') {
            return Err(Error::fatal(format!("{name} cannot contain newline")));
        }
        // "auto" is only meaningful to commands that inspect the message being edited.
        marker = if value.eq_ignore_ascii_case(b"auto") { b"#".to_vec() } else { value.to_vec() };
    }
    Ok(marker)
}
