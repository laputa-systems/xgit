//! Pickaxe filtering (`-S`, `-G`), ported from upstream `diffcore-pickaxe.c`.

use crate::diff::patch::side_bytes;
use crate::diff::{FilePair, Options, PickaxeKind};
use crate::odb::Odb;
use crate::regex::{Flags as RegexFlags, LineStart, Regex, Syntax};
use crate::xdiff;
use crate::{Error, Result};

fn contains_literal(hay: &[u8], needle: &[u8], limit: u32) -> u32 {
    if needle.is_empty() || hay.len() < needle.len() {
        return 0;
    }
    let mut count = 0u32;
    let mut at = 0usize;
    while at + needle.len() <= hay.len() {
        if &hay[at..at + needle.len()] == needle {
            count += 1;
            at += needle.len();
            if limit != 0 && count == limit {
                return count;
            }
        } else {
            at += 1;
        }
    }
    count
}

fn contains_regex(regex: &Regex, hay: &[u8], limit: u32) -> Result<u32> {
    let mut count = 0u32;
    let mut at = 0usize;
    let mut first = true;
    while at < hay.len() {
        let line_start = if first { LineStart::Yes } else { LineStart::No };
        first = false;
        let Some(found) = regex.find(&hay[at..], line_start)? else { break };
        let consumed = found.end;
        at += consumed;
        if at < hay.len() && found.start == found.end {
            at += 1;
        }
        count += 1;
        if limit != 0 && count == limit {
            return Ok(count);
        }
    }
    Ok(count)
}

fn compile_regex(options: &Options) -> Result<Option<Regex>> {
    let Some(pickaxe) = &options.pickaxe else { return Ok(None) };
    let use_regex = pickaxe.kind == PickaxeKind::Regex
        || (pickaxe.kind == PickaxeKind::String && options.pickaxe_regex);
    if !use_regex {
        return Ok(None);
    }
    let flags = RegexFlags {
        ignore_case: options.pickaxe_ignore_case,
        newline: true,
        utf8: false,
    };
    match Regex::compile(&pickaxe.pattern, Syntax::Extended, flags) {
        Ok(regex) => Ok(Some(regex)),
        Err(error) => Err(Error::fatal(format!("invalid regex: {error:?}"))),
    }
}

fn has_changes(data1: &[u8], data2: &[u8], regex: Option<&Regex>, needle: &[u8]) -> Result<bool> {
    let c1 = match regex {
        Some(regex) => contains_regex(regex, data1, 0)?,
        None => contains_literal(data1, needle, 0),
    };
    let c2 = match regex {
        Some(regex) => contains_regex(regex, data2, c1 + 1)?,
        None => contains_literal(data2, needle, c1 + 1),
    };
    Ok(c1 != c2)
}

fn diff_grep(
    options: &Options,
    data1: &[u8],
    data2: &[u8],
    regex: &Regex,
) -> Result<bool> {
    let emit = xdiff::EmitOptions {
        ctxlen: options.context,
        interhunkctxlen: options.interhunkcontext,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = xdiff::diff(data1, data2, 0, &emit);
    for hunk in hunks {
        for line in hunk.lines {
            match line.kind {
                xdiff::LineKind::Delete | xdiff::LineKind::Insert => {
                    if regex.is_match(&line.text)? {
                        return Ok(true);
                    }
                }
                xdiff::LineKind::Context => {}
            }
        }
    }
    Ok(false)
}

fn pickaxe_match(options: &Options, pair: &FilePair, odb: &Odb, regex: Option<&Regex>) -> Result<bool> {
    if !pair.one.is_valid() && !pair.two.is_valid() {
        return Ok(false);
    }
    if let Some(object) = options.find_object {
        return Ok((pair.one.is_valid() && pair.one.oid == object)
            || (pair.two.is_valid() && pair.two.oid == object));
    }
    let Some(pickaxe) = &options.pickaxe else { return Ok(false) };
    let is_grep = pickaxe.kind == PickaxeKind::Regex;
    if is_grep && !options.text {
        let one_binary = pair.one.is_valid()
            && xdiff::is_binary(&side_bytes(options, odb, &pair.one).unwrap_or_default());
        let two_binary = pair.two.is_valid()
            && xdiff::is_binary(&side_bytes(options, odb, &pair.two).unwrap_or_default());
        if one_binary || two_binary {
            return Ok(false);
        }
    }
    let data1 = if pair.one.is_valid() { side_bytes(options, odb, &pair.one)? } else { Vec::new() };
    let data2 = if pair.two.is_valid() { side_bytes(options, odb, &pair.two)? } else { Vec::new() };
    if is_grep {
        let Some(regex) = regex else { return Ok(false) };
        diff_grep(options, &data1, &data2, regex)
    } else {
        has_changes(&data1, &data2, regex, &pickaxe.pattern)
    }
}

pub fn diffcore_pickaxe(
    options: &Options,
    pairs: &mut Vec<FilePair>,
    odb: &Odb,
) -> Result<()> {
    if options.pickaxe.is_none() && options.find_object.is_none() {
        return Ok(());
    }
    let regex = compile_regex(options)?;
    if options.pickaxe_all {
        for pair in pairs.iter() {
            if pickaxe_match(options, pair, odb, regex.as_ref())? {
                return Ok(());
            }
        }
        pairs.clear();
        return Ok(());
    }
    let mut kept = Vec::new();
    for pair in pairs.drain(..) {
        if pickaxe_match(options, &pair, odb, regex.as_ref())? {
            kept.push(pair);
        }
    }
    *pairs = kept;
    Ok(())
}
