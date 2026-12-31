//! `git range-diff`: compare two versions of a patch series.
//!
//! Ported from upstream `range-diff.c`, `builtin/range-diff.c` and
//! `linear-assignment.c`.

mod inner;
mod log;
mod parse;

pub use log::NoteArg;
use inner::Palette;
use parse::Patch;

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use crate::color::ColorBool;
use crate::config::Config;
use crate::date::{self, DateMode};
use crate::diff::{self, Options as DiffOptions};
use crate::environment::Environment;
use crate::notes::DisplayOptions;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::revwalk::Revision;
use crate::xdiff;
use crate::{Error, Result};

use crate::linear_assignment::{COST_MAX, compute_assignment};

pub const CREATION_FACTOR_DEFAULT: i64 = 60;
pub const MAX_MEMORY_DEFAULT: u64 = 4 * 1024 * 1024 * 1024;

pub struct Request<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub names: &'a ObjectNames<'a>,
    pub config: &'a Config,
}

pub struct ShowOptions<'a> {
    pub creation_factor: i64,
    pub dual_color: bool,
    pub left_only: bool,
    pub right_only: bool,
    pub max_memory: u64,
    pub use_color: bool,
    pub diff: DiffOptions,
    pub notes: &'a [NoteArg],
    pub diff_merges: Option<&'a [u8]>,
    pub paths: &'a [Vec<u8>],
    pub extra_revisions: &'a [Vec<u8>],
}

const USAGE_LINES: &str = "\
usage: git range-diff [<options>] <old-base>..<old-tip> <new-base>..<new-tip>
   or: git range-diff [<options>] <old-tip>...<new-tip>
   or: git range-diff [<options>] <base> <old-tip> <new-tip>
";

fn usage_error(reason: Vec<u8>) -> Error {
    let mut text = b"error: ".to_vec();
    text.extend_from_slice(&reason);
    text.extend_from_slice(b"\n\n");
    text.extend_from_slice(USAGE_LINES.as_bytes());
    Error::Usage { text, requested: false }
}

fn failed(message: Vec<u8>) -> Error {
    Error::Failed { message, status: 129 }
}

fn required_value(name: &str, value: Option<&[u8]>, next: Option<&[u8]>) -> Result<(Vec<u8>, bool)> {
    match (value, next) {
        (Some(value), _) => Ok((value.to_vec(), false)),
        (None, Some(next)) => Ok((next.to_vec(), true)),
        (None, None) => Err(failed(format!("option `{name}' requires a value").into_bytes())),
    }
}

fn parse_integer(name: &str, value: &[u8]) -> Result<i64> {
    let Some((number, used)) = crate::number::leading_decimal(value) else {
        return Err(failed(format!("option `{name}' expects a numerical value").into_bytes()));
    };
    let rest = &value[used..];
    if rest.iter().any(|&byte| !crate::ctype::is_space(byte)) {
        return Err(failed(format!("option `{name}' expects a numerical value").into_bytes()));
    }
    Ok(number)
}

fn parse_size(value: &[u8]) -> Result<u64> {
    let invalid = || Error::Failed {
        message: [b"invalid max-memory value: ", value].concat(),
        status: 129,
    };
    let text = value;
    if text.is_empty() || !text[0].is_ascii_digit() {
        return Err(invalid());
    }
    let mut end = 0usize;
    while end < text.len() && text[end].is_ascii_digit() {
        end += 1;
    }
    let mut number: u64 = 0;
    for &byte in &text[..end] {
        number = number
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or_else(invalid)?;
    }
    if end < text.len() {
        let factor = match text[end] {
            b'k' | b'K' => 1024u64,
            b'm' | b'M' => 1024 * 1024,
            b'g' | b'G' => 1024 * 1024 * 1024,
            _ => return Err(invalid()),
        };
        if end + 1 != text.len() {
            return Err(invalid());
        }
        number = number.checked_mul(factor).ok_or_else(invalid)?;
    }
    Ok(number)
}

fn parse_color_choice(value: Option<&[u8]>, negated: bool) -> Result<ColorBool> {
    if negated {
        return Ok(ColorBool::Never);
    }
    let Some(value) = value else { return Ok(ColorBool::Always) };
    if value.is_empty() {
        return Ok(ColorBool::Always);
    }
    if let Some(named) = ColorBool::from_name(value) {
        return Ok(named);
    }
    if let Some(flag) = crate::config::parse_bool(value) {
        return Ok(if flag { ColorBool::Always } else { ColorBool::Never });
    }
    let mut text = b"unsupported diff --color value: ".to_vec();
    text.extend_from_slice(value);
    Err(failed(text))
}

fn default_diff_options(request: &Request<'_>) -> Result<DiffOptions> {
    let mut diff = DiffOptions::new();
    diff.read_config(request.config, request.environment)?;
    diff.recursive = true;
    diff.allow_textconv = true;
    diff.set_runtime(request.environment, request.repository, request.odb.notices())?;
    let configured = pretty::configured_abbrev(request.config, None)?;
    let hex_len = request.odb.hash().hex_len();
    diff.abbrev = if configured < 0 {
        diff::DEFAULT_ABBREV
    } else if configured as usize >= hex_len {
        hex_len
    } else {
        configured as usize
    };
    Ok(diff)
}

/// Options for `format-patch --range-diff`: plain colors off unless asked.
pub fn new_format_patch_diff(request: &Request<'_>) -> Result<DiffOptions> {
    let mut diff = DiffOptions::new();
    diff.recursive = true;
    let configured = pretty::configured_abbrev(request.config, None)?;
    let hex_len = request.odb.hash().hex_len();
    diff.abbrev = if configured < 0 {
        diff::DEFAULT_ABBREV
    } else if configured as usize >= hex_len {
        hex_len
    } else {
        configured as usize
    };
    diff.finalize(request.odb.hash(), request.config)?;
    Ok(diff)
}

pub fn notes_args_from_display(show_notes: bool, notes: &DisplayOptions) -> Vec<NoteArg> {
    if !show_notes {
        return vec![NoteArg::NoNotes];
    }
    if notes.use_default_notes > 0
        || (notes.use_default_notes == -1 && notes.extra_notes_refs.is_empty())
    {
        return vec![NoteArg::Default];
    }
    notes.extra_notes_refs.iter().map(|reference| NoteArg::Ref(reference.clone())).collect()
}

struct Parsed {
    creation_factor: i64,
    max_memory: u64,
    simple_color: i32,
    left_only: bool,
    right_only: bool,
    color_choice: Option<ColorBool>,
    diff: DiffOptions,
    notes: Vec<NoteArg>,
    diff_merges: Option<Vec<u8>>,
    operands: Vec<Vec<u8>>,
    dash_dash: Option<usize>,
    tail: Vec<Vec<u8>>,
}

fn parse_long_option(
    parsed: &mut Parsed,
    raw: &[Vec<u8>],
    index: &mut usize,
    arg: &[u8],
) -> Result<()> {
    let body = &arg[2..];
    let (name_bytes, value) = match body.iter().position(|&byte| byte == b'=') {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let name = std::str::from_utf8(name_bytes).map_err(|_| failed(b"unknown option".to_vec()))?;
    let next = raw.get(*index + 1).map(Vec::as_slice);
    match name {
        "creation-factor" => {
            let (text, consumed) = required_value("creation-factor", value, next)?;
            parsed.creation_factor = parse_integer("creation-factor", &text)?;
            if consumed {
                *index += 1;
            }
            return Ok(());
        }
        "max-memory" => {
            let (text, consumed) = required_value("max-memory", value, next)?;
            parsed.max_memory = parse_size(&text)?;
            if consumed {
                *index += 1;
            }
            return Ok(());
        }
        "dual-color" => {
            parsed.simple_color = 0;
            return Ok(());
        }
        "no-dual-color" => {
            parsed.simple_color = 1;
            return Ok(());
        }
        "left-only" | "no-left-only" => {
            parsed.left_only = name == "left-only";
            return Ok(());
        }
        "right-only" | "no-right-only" => {
            parsed.right_only = name == "right-only";
            return Ok(());
        }
        "no-notes" => {
            parsed.notes.push(NoteArg::NoNotes);
            return Ok(());
        }
        "notes" => {
            parsed.notes.push(match value {
                Some(reference) => NoteArg::Ref(reference.to_vec()),
                None => NoteArg::Default,
            });
            return Ok(());
        }
        "diff-merges" => {
            let (text, consumed) = required_value("diff-merges", value, next)?;
            parsed.diff_merges = Some(text);
            if consumed {
                *index += 1;
            }
            return Ok(());
        }
        "no-diff-merges" => {
            parsed.diff_merges = Some(b"off".to_vec());
            return Ok(());
        }
        "remerge-diff" => {
            parsed.diff_merges = Some(b"remerge".to_vec());
            return Ok(());
        }
        "color" | "no-color" => {
            parsed.color_choice = Some(parse_color_choice(value, name == "no-color")?);
            return Ok(());
        }
        "output" => return Err(Error::unsupported("--output with range-diff")),
        "help" => {
            return Err(Error::Usage {
                text: USAGE_LINES.as_bytes().to_vec(),
                requested: true,
            });
        }
        _ => {}
    }
    let next = raw.get(*index + 1).map(Vec::as_slice);
    match diff::options::parse_long(&mut parsed.diff, name_bytes, value, next)? {
        Some(consumed_next) => {
            if consumed_next {
                *index += 1;
            }
            Ok(())
        }
        None => Err(failed([b"unknown option `", name_bytes, b"'"].concat())),
    }
}

fn parse_short_options(
    parsed: &mut Parsed,
    raw: &[Vec<u8>],
    index: &mut usize,
    arg: &[u8],
) -> Result<()> {
    if arg == b"-h" {
        return Err(Error::Usage { text: USAGE_LINES.as_bytes().to_vec(), requested: true });
    }
    let mut offset = 1usize;
    while offset < arg.len() {
        let ch = arg[offset] as char;
        let rest = &arg[offset + 1..];
        let next = raw.get(*index + 1).map(Vec::as_slice);
        match diff::options::parse_short(&mut parsed.diff, ch, rest, next)? {
            Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                if consumed_next {
                    *index += 1;
                }
                if took_rest {
                    break;
                }
                offset += 1;
            }
            None => {
                let mut text = b"unknown switch `".to_vec();
                text.push(ch as u8);
                text.push(b'\'');
                return Err(failed(text));
            }
        }
    }
    Ok(())
}

fn parse_cli(
    request: &Request<'_>,
    arguments: &[Vec<u8>],
) -> Result<Parsed> {
    let mut parsed = Parsed {
        creation_factor: CREATION_FACTOR_DEFAULT,
        max_memory: MAX_MEMORY_DEFAULT,
        simple_color: -1,
        left_only: false,
        right_only: false,
        color_choice: None,
        diff: default_diff_options(request)?,
        notes: Vec::new(),
        diff_merges: None,
        operands: Vec::new(),
        dash_dash: None,
        tail: Vec::new(),
    };
    let mut index = 0usize;
    let mut end_of_options = false;
    while index < arguments.len() {
        let arg = arguments[index].clone();
        if arg == b"--" {
            parsed.dash_dash = Some(parsed.operands.len());
            parsed.tail = arguments[index + 1..].to_vec();
            break;
        }
        if !end_of_options && arg == b"--end-of-options" {
            end_of_options = true;
            index += 1;
            continue;
        }
        if !end_of_options && arg.starts_with(b"--") && arg.len() > 2 {
            parse_long_option(&mut parsed, arguments, &mut index, &arg)?;
        } else if !end_of_options && arg.starts_with(b"-") && arg.len() > 1 {
            parse_short_options(&mut parsed, arguments, &mut index, &arg)?;
        } else {
            parsed.operands.push(arg);
        }
        index += 1;
    }
    Ok(parsed)
}

fn color_from_config(config: &Config) -> Result<ColorBool> {
    let mut ui = ColorBool::Auto;
    let mut diff = None;
    for entry in config.entries() {
        if entry.key == b"color.ui" {
            ui = ColorBool::from_entry(entry)?;
        }
        if entry.key == b"color.diff" || entry.key == b"diff.color" {
            diff = Some(ColorBool::from_entry(entry)?);
        }
    }
    Ok(diff.unwrap_or(ui))
}

fn resolve_committish(request: &Request<'_>, name: &[u8]) -> Result<Option<Oid>> {
    let revision = Revision::new(
        request.odb,
        request.repository,
        request.environment,
        request.directory,
        request.refs,
        request.config,
    );
    revision.resolve_committish(name)
}

fn commit_parents(request: &Request<'_>, oid: Oid) -> Result<Option<Vec<Oid>>> {
    let Some((commit_oid, _)) = request.odb.read_peeled(&oid, ObjectKind::Commit)? else {
        return Ok(None);
    };
    let Some(headers) = request.odb.commit(&commit_oid)? else { return Ok(None) };
    Ok(Some(headers.parents))
}

fn find_dotdot_outside_braces(arg: &[u8]) -> Option<usize> {
    let mut at = 0usize;
    let mut brace = 0i32;
    while at + 1 < arg.len() {
        match arg[at] {
            b'{' if at > 0 && arg[at - 1] == b'^' => {
                brace += 1;
                at += 1;
            }
            b'{' => {
                brace += 1;
                at += 1;
            }
            b'}' if brace > 0 => {
                brace -= 1;
                at += 1;
            }
            b'.' if brace == 0 && arg[at + 1] == b'.' => return Some(at),
            _ => at += 1,
        }
    }
    None
}

pub fn is_range_diff_range(request: &Request<'_>, arg: &[u8]) -> Result<bool> {
    if let Some(base) = arg.strip_suffix(b"^!") {
        if base.is_empty() {
            return Ok(false);
        }
        let Some(oid) = resolve_committish(request, base)? else { return Ok(false) };
        let Some(parents) = commit_parents(request, oid)? else { return Ok(false) };
        return Ok(!parents.is_empty());
    }
    if let Some(mark) = arg.windows(2).rposition(|pair| pair == b"^-") {
        let base = &arg[..mark];
        let suffix = &arg[mark + 2..];
        if !base.is_empty() {
            let number = if suffix.is_empty() {
                Some(1i64)
            } else {
                std::str::from_utf8(suffix).ok().and_then(|text| text.parse::<i64>().ok())
            };
            if let Some(number) = number
                && number >= 1
                && let Some(oid) = resolve_committish(request, base)?
                && let Some(parents) = commit_parents(request, oid)?
                && number <= parents.len() as i64
            {
                return Ok(true);
            }
        }
    }
    if let Some(at) = find_dotdot_outside_braces(arg) {
        let symmetric = arg.get(at + 2) == Some(&b'.');
        let right_start = at + 2 + usize::from(symmetric);
        let left = if at == 0 { &b"HEAD"[..] } else { &arg[..at] };
        let right = if right_start >= arg.len() { &b"HEAD"[..] } else { &arg[right_start..] };
        let left_ok = resolve_committish(request, left)?.is_some();
        let right_ok = resolve_committish(request, right)?.is_some();
        return Ok(left_ok && right_ok);
    }
    Ok(false)
}

fn push_num(out: &mut Vec<u8>, value: usize, width: usize) {
    let text = value.to_string();
    for _ in text.len()..width {
        out.push(b' ');
    }
    out.extend_from_slice(text.as_bytes());
}

fn push_padded(out: &mut Vec<u8>, text: &[u8], width: usize) {
    for _ in text.len()..width {
        out.push(b' ');
    }
    out.extend_from_slice(text);
}

fn decimal_width(value: usize) -> usize {
    value.to_string().len()
}

fn render_subject(request: &Request<'_>, oid: Oid) -> Result<Option<Vec<u8>>> {
    let Some((commit_oid, _)) = request.odb.read_peeled(&oid, ObjectKind::Commit)? else {
        return Ok(None);
    };
    let commit = PrettyCommit::load(request.odb, commit_oid, 0)?;
    let context = PrettyContext {
        format: CommitFormat::Oneline,
        user_format: b"",
        date_mode: DateMode::default(),
        date_mode_explicit: false,
        abbrev: -1,
        use_color: false,
        expand_tabs_in_log: 0,
        output_encoding: b"UTF-8".to_vec(),
        graph_width: 0,
        mailmap: None,
        decorations: None,
        decoration_full: false,
        sources: None,
        grep: None,
        config: request.config,
        repository: request.repository,
        environment: request.environment,
        directory: request.directory,
        odb: request.odb,
        refs: request.refs,
        names: request.names,
        now: date::now(request.environment),
        rev_nr: None,
        subject_prefix: b"PATCH".to_vec(),
    };
    let mut out = Vec::new();
    pretty::render_commit(&context, &commit, &mut out)?;
    Ok(Some(out))
}

fn find_exact_matches(a: &mut [Patch], b: &mut [Patch]) {
    let mut map: HashMap<Vec<u8>, VecDeque<usize>> = HashMap::new();
    for (index, patch) in a.iter().enumerate() {
        map.entry(patch.diff().to_vec()).or_default().push_back(index);
    }
    for (index, patch) in b.iter_mut().enumerate() {
        let key = patch.diff().to_vec();
        let Some(queue) = map.get_mut(&key) else { continue };
        while let Some(candidate) = queue.pop_front() {
            if a[candidate].matching < 0 {
                a[candidate].matching = index as i32;
                patch.matching = candidate as i32;
                break;
            }
        }
    }
}

fn diffsize(a: &[u8], b: &[u8]) -> i64 {
    let emit = xdiff::EmitOptions {
        ctxlen: 3,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = xdiff::diff(a, b, 0, &emit);
    let mut count = hunks.len() as i64;
    for hunk in hunks {
        count += hunk.lines.len() as i64;
    }
    count
}

fn get_correspondences(
    a: &mut [Patch],
    b: &mut [Patch],
    creation_factor: i64,
    max_memory: u64,
) -> Result<()> {
    let n = a.len() + b.len();
    if n == 0 {
        return Ok(());
    }
    let cost_size = n.checked_mul(n).ok_or_else(|| Error::fatal("range-diff: cost matrix too large"))?;
    let cost_bytes = (cost_size as u64).saturating_mul(4);
    if cost_bytes >= max_memory {
        return Err(Error::fatal(format!(
            "range-diff: unable to compute the range-diff, since it exceeds the maximum memory for the cost matrix: {} ({} bytes) needed, limited to {} ({} bytes)",
            crate::progress::humanise_bytes(cost_bytes),
            cost_bytes,
            crate::progress::humanise_bytes(max_memory),
            max_memory
        )));
    }
    let mut cost = vec![0i64; cost_size];
    let mut a2b = vec![-1i32; n];
    let mut b2a = vec![-1i32; n];
    for i in 0..a.len() {
        for j in 0..b.len() {
            let value = if a[i].matching == j as i32 {
                0
            } else if a[i].matching < 0 && b[j].matching < 0 {
                diffsize(a[i].diff(), b[j].diff())
            } else {
                COST_MAX
            };
            cost[i + n * j] = value;
        }
        let pad = if a[i].matching < 0 {
            a[i].diffsize * creation_factor / 100
        } else {
            COST_MAX
        };
        for j in b.len()..n {
            cost[i + n * j] = pad;
        }
    }
    for j in 0..b.len() {
        let pad = if b[j].matching < 0 {
            b[j].diffsize * creation_factor / 100
        } else {
            COST_MAX
        };
        for i in a.len()..n {
            cost[i + n * j] = pad;
        }
    }
    for i in a.len()..n {
        for j in b.len()..n {
            cost[i + n * j] = 0;
        }
    }
    compute_assignment(n, n, &cost, &mut a2b, &mut b2a);
    let _ = b2a;
    for i in 0..a.len() {
        let target = a2b[i];
        if target >= 0 && (target as usize) < b.len() {
            a[i].matching = target;
            b[target as usize].matching = i as i32;
        }
    }
    Ok(())
}

pub fn show_range_diff(
    request: &Request<'_>,
    range1: &[u8],
    range2: &[u8],
    options: &ShowOptions<'_>,
) -> Result<Vec<u8>> {
    if options.left_only && options.right_only {
        return Err(Error::Failed {
            message: b"options '--left-only' and '--right-only' cannot be used together".to_vec(),
            status: 255,
        });
    }
    let include_merges = options.diff_merges.is_some();
    let log_options = log::LogOptions {
        notes: options.notes,
        diff_merges: options.diff_merges,
        paths: options.paths,
        extra_revisions: options.extra_revisions,
    };
    let raw1 = log::run_log(request, range1, &log_options)?;
    let mut branch1 = parse::parse_log(&raw1, request.odb.hash(), include_merges)?;
    let raw2 = log::run_log(request, range2, &log_options)?;
    let mut branch2 = parse::parse_log(&raw2, request.odb.hash(), include_merges)?;
    find_exact_matches(&mut branch1, &mut branch2);
    get_correspondences(
        &mut branch1,
        &mut branch2,
        options.creation_factor,
        options.max_memory,
    )?;
    let palette = Palette::new(request.config, options.use_color);
    let mut out = Vec::new();
    output(
        request,
        &mut branch1,
        &mut branch2,
        options,
        &palette,
        &mut out,
    )?;
    Ok(out)
}

fn output(
    request: &Request<'_>,
    a: &mut [Patch],
    b: &mut [Patch],
    options: &ShowOptions<'_>,
    palette: &Palette,
    out: &mut Vec<u8>,
) -> Result<()> {
    let width = decimal_width(1 + a.len().max(b.len()));
    let mut dashes: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    let mut current_format = options.diff.output_format;
    if current_format == 0 {
        current_format = diff::DIFF_FORMAT_PATCH;
    }
    while i < a.len() || j < b.len() {
        while i < a.len() && a[i].shown {
            i += 1;
        }
        if i < a.len() && a[i].matching < 0 {
            if !options.right_only {
                output_pair_header(
                    request,
                    palette,
                    &options.diff,
                    width,
                    &mut dashes,
                    Some(&a[i]),
                    None,
                    out,
                )?;
            }
            i += 1;
            continue;
        }
        while j < b.len() && b[j].matching < 0 {
            if !options.left_only {
                output_pair_header(
                    request,
                    palette,
                    &options.diff,
                    width,
                    &mut dashes,
                    None,
                    Some(&b[j]),
                    out,
                )?;
            }
            j += 1;
        }
        if j < b.len() {
            let a_index = b[j].matching as usize;
            output_pair_header(
                request,
                palette,
                &options.diff,
                width,
                &mut dashes,
                Some(&a[a_index]),
                Some(&b[j]),
                out,
            )?;
            if current_format & diff::DIFF_FORMAT_NO_OUTPUT == 0 {
                inner::render_inner(
                    request.config,
                    request.odb,
                    &options.diff,
                    palette,
                    options.dual_color,
                    &a[a_index].patch,
                    &b[j].patch,
                    out,
                )?;
            }
            a[a_index].shown = true;
            j += 1;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn output_pair_header(
    request: &Request<'_>,
    palette: &Palette,
    diff_options: &DiffOptions,
    patch_no_width: usize,
    dashes: &mut Vec<u8>,
    a_util: Option<&Patch>,
    b_util: Option<&Patch>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let oid = a_util.or(b_util).map(|patch| patch.oid).unwrap_or_else(|| Oid::null(request.odb.hash()));
    let abbrev = diff_options.abbrev as i32;
    let abbrev = if abbrev < 0 { diff::DEFAULT_ABBREV as i32 } else { abbrev };
    if dashes.is_empty() {
        let sample = pretty::abbreviate_for(request.names, &oid, abbrev)?;
        dashes.resize(sample.len(), b'-');
    }
    let status;
    let color: &[u8];
    if b_util.is_none() {
        color = &palette.old;
        status = '<';
    } else if a_util.is_none() {
        color = &palette.new;
        status = '>';
    } else if let (Some(a), Some(b)) = (a_util, b_util) {
        color = &palette.commit;
        status = if a.patch != b.patch { '!' } else { '=' };
    } else {
        color = &palette.commit;
        status = '=';
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(if status == '!' { &palette.old } else { color });
    if let Some(a) = a_util {
        push_num(&mut buf, (a.index + 1) as usize, patch_no_width);
        buf.extend_from_slice(b":  ");
        buf.extend_from_slice(&pretty::abbreviate_for(request.names, &a.oid, abbrev)?);
        buf.push(b' ');
    } else {
        push_padded(&mut buf, b"-", patch_no_width);
        buf.extend_from_slice(b":  ");
        buf.extend_from_slice(dashes);
        buf.push(b' ');
    }
    if status == '!' {
        buf.extend_from_slice(&palette.reset);
        buf.extend_from_slice(color);
    }
    buf.push(status as u8);
    if status == '!' {
        buf.extend_from_slice(&palette.reset);
        buf.extend_from_slice(&palette.new);
    }
    if let Some(b) = b_util {
        buf.push(b' ');
        push_num(&mut buf, (b.index + 1) as usize, patch_no_width);
        buf.extend_from_slice(b":  ");
        buf.extend_from_slice(&pretty::abbreviate_for(request.names, &b.oid, abbrev)?);
    } else {
        buf.push(b' ');
        push_padded(&mut buf, b"-", patch_no_width);
        buf.extend_from_slice(b":  ");
        buf.extend_from_slice(dashes);
    }
    if let Some(subject) = render_subject(request, oid)? {
        if status == '!' {
            buf.extend_from_slice(&palette.reset);
            buf.extend_from_slice(color);
        }
        buf.push(b' ');
        buf.extend_from_slice(&subject);
    }
    buf.extend_from_slice(&palette.reset);
    buf.push(b'\n');
    out.extend_from_slice(&buf);
    Ok(())
}

fn tail_parts(parsed: &Parsed, consumed: usize) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    if parsed.dash_dash.is_some() {
        (parsed.tail.clone(), Vec::new())
    } else if parsed.operands.len() > consumed {
        (Vec::new(), parsed.operands[consumed..].to_vec())
    } else {
        (Vec::new(), Vec::new())
    }
}

pub fn run(
    request: &Request<'_>,
    arguments: &[Vec<u8>],
    stdout_is_terminal: bool,
) -> Result<Vec<u8>> {
    let mut parsed = parse_cli(request, arguments)?;
    let dash = parsed.dash_dash;
    let args = &parsed.operands;
    let argc = args.len();
    let consumed: usize;
    let (range1, range2): (Vec<u8>, Vec<u8>);

    let three = dash == Some(3)
        || (dash.is_none()
            && argc > 2
            && resolve_committish(request, &args[0])?.is_some()
            && resolve_committish(request, &args[1])?.is_some()
            && resolve_committish(request, &args[2])?.is_some());
    if three {
        for index in 0..3 {
            if resolve_committish(request, &args[index])?.is_none() {
                let mut reason = b"not a revision: '".to_vec();
                reason.extend_from_slice(&args[index]);
                reason.push(b'\'');
                return Err(usage_error(reason));
            }
        }
        range1 = [&args[0][..], b"..", &args[1][..]].concat();
        range2 = [&args[0][..], b"..", &args[2][..]].concat();
        consumed = 3;
    } else {
        let two = dash == Some(2)
            || (dash.is_none()
                && argc > 1
                && is_range_diff_range(request, &args[0])?
                && is_range_diff_range(request, &args[1])?);
        if two {
            if dash.is_some() {
                for index in 0..2 {
                    if !is_range_diff_range(request, &args[index])? {
                        let mut reason = b"not a commit range: '".to_vec();
                        reason.extend_from_slice(&args[index]);
                        reason.push(b'\'');
                        return Err(usage_error(reason));
                    }
                }
            }
            range1 = args[0].clone();
            range2 = args[1].clone();
            consumed = 2;
        } else {
            let one = dash == Some(1)
                || (dash.is_none()
                    && argc > 0
                    && args[0].windows(3).any(|window| window == b"..."));
            if !one {
                return Err(usage_error(b"need two commit ranges".to_vec()));
            }
            let dots = args[0].windows(3).position(|window| window == b"...");
            let Some(dots) = dots else {
                let mut reason = b"not a symmetric range: '".to_vec();
                reason.extend_from_slice(&args[0]);
                reason.push(b'\'');
                return Err(usage_error(reason));
            };
            let a: &[u8] = if dots == 0 { b"HEAD" } else { &args[0][..dots] };
            let after = &args[0][dots + 3..];
            let b: &[u8] = if after.is_empty() { b"HEAD" } else { after };
            range1 = [b, b"..", a].concat();
            range2 = [a, b"..", b].concat();
            consumed = 1;
        }
    }

    let (paths, extra_revisions) = tail_parts(&parsed, consumed);
    let use_color = match parsed.color_choice {
        Some(choice) => choice.wants_color(request.environment, stdout_is_terminal)?,
        None => color_from_config(request.config)?
            .wants_color(request.environment, stdout_is_terminal)?,
    };
    let use_color = use_color || parsed.simple_color == 0;
    parsed.diff.color = use_color;
    parsed.diff.finalize(request.odb.hash(), request.config)?;
    let dual_color = parsed.simple_color < 1;
    let options = ShowOptions {
        creation_factor: parsed.creation_factor,
        dual_color,
        left_only: parsed.left_only,
        right_only: parsed.right_only,
        max_memory: parsed.max_memory,
        use_color,
        diff: parsed.diff,
        notes: &parsed.notes,
        diff_merges: parsed.diff_merges.as_deref(),
        paths: &paths,
        extra_revisions: &extra_revisions,
    };
    show_range_diff(request, &range1, &range2, &options)
}
