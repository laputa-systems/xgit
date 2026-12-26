//! Pickaxe filtering (`-S`, `-G`), ported from upstream `diffcore-pickaxe.c`.

use crate::attributes::{Attributes, Direction, Sources};
use crate::convert::Converter;
use crate::diff::patch::side_bytes;
use crate::diff::{FilePair, FileSpec, Options, PickaxeKind, Runtime};
use crate::odb::Odb;
use crate::regex::{Flags as RegexFlags, LineStart, Regex, Syntax};
use crate::userdiff::Textconv;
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

/// The attributes a pickaxe textconv needs, loaded from the runtime repository snapshot.
fn pickaxe_attributes(runtime: &Runtime) -> Result<Option<Attributes>> {
    let Some(repository) = &runtime.repository else { return Ok(None) };
    let mut attributes = Attributes::load(
        &runtime.environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none()
        && !repository.config.flag("core.bare")?.unwrap_or(false)
    {
        attributes.set_direction(Direction::Index);
    }
    Ok(Some(attributes))
}

fn textconv_command(
    runtime: Option<&Runtime>,
    attributes: Option<&Attributes>,
    sources: Sources<'_>,
    spec: &FileSpec,
) -> Result<Option<Vec<u8>>> {
    let (Some(runtime), Some(attributes)) = (runtime, attributes) else { return Ok(None) };
    if !spec.is_valid() || spec.mode & 0o170_000 != 0o100_000 {
        return Ok(None);
    }
    runtime.userdiff.textconv_driver(attributes, sources, &spec.path, spec.mode)
}

fn side_is_binary(
    runtime: Option<&Runtime>,
    attributes: Option<&Attributes>,
    sources: Sources<'_>,
    spec: &FileSpec,
    data: &[u8],
) -> Result<bool> {
    if !spec.is_valid() {
        return Ok(false);
    }
    let configured = match (runtime, attributes) {
        (Some(runtime), Some(attributes)) => {
            runtime.userdiff.load_driver(attributes, sources, &spec.path, spec.mode)?.binary
        }
        _ => None,
    };
    Ok(configured.unwrap_or_else(|| xdiff::is_binary(data)))
}

fn fill_textconv(
    runtime: Option<&Runtime>,
    attributes: Option<&Attributes>,
    sources: Sources<'_>,
    spec: &FileSpec,
    data: Vec<u8>,
    command: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let Some(command) = command else { return Ok(data) };
    let Some(runtime) = runtime else { return Ok(data) };
    let Some(attributes) = attributes else { return Ok(data) };
    let Some(repository) = &runtime.repository else { return Ok(data) };
    let converter = Converter::load(
        &runtime.environment,
        &repository.config,
        Some(repository),
        &runtime.notices,
    )?;
    let context = Textconv {
        attributes,
        sources,
        environment: &runtime.environment,
        converter: &converter,
        notices: &runtime.notices,
    };
    let _ = command;
    Ok(runtime
        .userdiff
        .textconv_oid_valid(&context, &spec.path, spec.oid, spec.oid_valid, &data)?
        .unwrap_or(data))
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
    let runtime = if options.allow_textconv { options.runtime() } else { None };
    let attributes = match runtime {
        Some(runtime) => pickaxe_attributes(runtime)?,
        None => None,
    };
    let sources = Sources {
        repository: runtime.and_then(|runtime| runtime.repository.as_ref()),
        odb: Some(odb),
        index: None,
    };
    let textconv_one = textconv_command(runtime, attributes.as_ref(), sources, &pair.one)?;
    let textconv_two = textconv_command(runtime, attributes.as_ref(), sources, &pair.two)?;
    if textconv_one == textconv_two && crate::diffcore::diff_unmodified_pair(pair) {
        return Ok(false);
    }
    let mut raw1 = if pair.one.is_valid() { side_bytes(options, odb, &pair.one)? } else { Vec::new() };
    let mut raw2 = if pair.two.is_valid() { side_bytes(options, odb, &pair.two)? } else { Vec::new() };
    if is_grep && !options.text {
        let one_binary = textconv_one.is_none()
            && side_is_binary(runtime, attributes.as_ref(), sources, &pair.one, &raw1)?;
        let two_binary = textconv_two.is_none()
            && side_is_binary(runtime, attributes.as_ref(), sources, &pair.two, &raw2)?;
        if one_binary || two_binary {
            return Ok(false);
        }
    }
    let data1 = fill_textconv(
        runtime,
        attributes.as_ref(),
        sources,
        &pair.one,
        std::mem::take(&mut raw1),
        textconv_one.as_deref(),
    )?;
    let data2 = fill_textconv(
        runtime,
        attributes.as_ref(),
        sources,
        &pair.two,
        std::mem::take(&mut raw2),
        textconv_two.as_deref(),
    )?;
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
