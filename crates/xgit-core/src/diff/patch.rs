//! Patch output, ported from upstream `diff.c` (`builtin_diff`, `fill_metainfo`,
//! `emit_hunk_header`, `diff_flush_patch`).

use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::quote;
use crate::{Error, Result};
use crate::xdiff;

use super::format::Formatting;
use super::{DiffEnv, FilePair, FileSpec, Options, DEFAULT_ABBREV};

pub const S_IFMT: u16 = 0o170_000;
pub const GITLINK: u16 = 0o160_000;
pub const DIRECTORY: u16 = 0o040_000;

pub fn side_bytes(options: &Options, odb: &Odb, spec: &FileSpec) -> Result<Vec<u8>> {
    if spec.mode == 0 {
        return Ok(Vec::new());
    }
    if let Some(content) = options.content_of(&spec.oid) {
        return Ok(content.to_vec());
    }
    if spec.mode & S_IFMT == GITLINK {
        let mut text = b"Subproject commit ".to_vec();
        text.extend_from_slice(spec.oid.to_string().as_bytes());
        if spec.mode & S_IFMT == GITLINK {
            text.push(b'\n');
        }
        return Ok(text);
    }
    if spec.oid.is_null() {
        return Err(Error::fatal(format!("unable to read blob object {}", spec.oid)));
    }
    let Some(object) = odb.read(&spec.oid)? else {
        return Err(Error::fatal(format!("unable to read blob object {}", spec.oid)));
    };
    if object.kind != ObjectKind::Blob {
        return Err(Error::fatal(format!("unable to read blob object {}", spec.oid)));
    }
    Ok(object.data)
}

pub(crate) fn quote_two(prefix: &[u8], path: &[u8], quote_path: bool) -> Vec<u8> {
    let mut qp = Vec::new();
    quote::quote_c_style(prefix, quote_path, &mut qp);
    let mut qpath = Vec::new();
    quote::quote_c_style(path, quote_path, &mut qpath);
    let needs = qp.starts_with(b"\"") || qpath.starts_with(b"\"");
    if !needs {
        let mut out = prefix.to_vec();
        out.extend_from_slice(path);
        return out;
    }
    let inner = |q: &[u8]| -> Vec<u8> {
        if q.len() >= 2 && q.first() == Some(&b'"') && q.last() == Some(&b'"') {
            q[1..q.len() - 1].to_vec()
        } else {
            q.to_vec()
        }
    };
    let mut out = Vec::new();
    out.push(b'"');
    out.extend_from_slice(&inner(&qp));
    out.extend_from_slice(&inner(&qpath));
    out.push(b'"');
    out
}

fn quoted(name: &[u8], quote_path: bool) -> Vec<u8> {
    let mut out = Vec::new();
    quote::quote_c_style(name, quote_path, &mut out);
    out
}

fn strip_leading_slash(path: &[u8]) -> &[u8] {
    path.strip_prefix(b"/").unwrap_or(path)
}

/// The metadata message `fill_metainfo` builds before `diff --git`. Returns `(msg, must_show_header)`.
fn metainfo(
    options: &Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
) -> Result<(Vec<u8>, bool)> {
    let odb = env.odb;
    let quote_path = env.quote_path;
    let mut msg = Vec::new();
    let mut must_show_header = true;
    let name_a = &pair.one.path;
    let name_b = &pair.two.path;
    match pair.status {
        super::STATUS_COPIED => {
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(format!("similarity index {}%\n", pair.similarity_index()).as_bytes());
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(b"copy from ");
            msg.extend_from_slice(&quoted(name_a, quote_path));
            msg.push(b'\n');
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(b"copy to ");
            msg.extend_from_slice(&quoted(name_b, quote_path));
            msg.push(b'\n');
        }
        super::STATUS_RENAMED => {
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(format!("similarity index {}%\n", pair.similarity_index()).as_bytes());
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(b"rename from ");
            msg.extend_from_slice(&quoted(name_a, quote_path));
            msg.push(b'\n');
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(b"rename to ");
            msg.extend_from_slice(&quoted(name_b, quote_path));
            msg.push(b'\n');
        }
        super::STATUS_MODIFIED if pair.score != 0 => {
            msg.extend_from_slice(&options.line_prefix);
            msg.extend_from_slice(
                format!("dissimilarity index {}%\n", pair.similarity_index()).as_bytes(),
            );
        }
        super::STATUS_MODIFIED => {
            must_show_header = false;
        }
        _ => {
            must_show_header = false;
        }
    }
    if pair.one.oid != pair.two.oid {
        let hex_len = pair.one.oid.kind().hex_len();
        let mut abbrev = if options.abbrev != 0 { options.abbrev } else { DEFAULT_ABBREV };
        if options.full_index {
            abbrev = hex_len;
        }
        if options.binary {
            let one_binary = side_bytes(options, odb, &pair.one)
                .map(|data| xdiff::is_binary(&data))
                .unwrap_or(false);
            let two_binary = side_bytes(options, odb, &pair.two)
                .map(|data| xdiff::is_binary(&data))
                .unwrap_or(false);
            if one_binary || two_binary {
                abbrev = hex_len;
            }
        }
        let formatting = Formatting::new(options, odb, quote_path, false);
        msg.extend_from_slice(&options.line_prefix);
        msg.extend_from_slice(b"index ");
        msg.extend_from_slice(&formatting.abbrev_oid(&pair.one.oid, abbrev)?);
        msg.extend_from_slice(b"..");
        msg.extend_from_slice(&formatting.abbrev_oid(&pair.two.oid, abbrev)?);
        if pair.one.mode == pair.two.mode {
            msg.extend_from_slice(format!(" {:06o}", pair.one.mode).as_bytes());
        }
        msg.push(b'\n');
    }
    Ok((msg, must_show_header))
}

fn prefixes(options: &Options) -> (Vec<u8>, Vec<u8>) {
    if options.reverse {
        (options.dst_prefix.clone(), options.src_prefix.clone())
    } else {
        (options.src_prefix.clone(), options.dst_prefix.clone())
    }
}

const EN85: &[u8; 85] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn encode_85(out: &mut Vec<u8>, mut data: &[u8]) {
    while !data.is_empty() {
        let mut acc: u32 = 0;
        let mut taken = 0usize;
        for shift in [24u32, 16, 8, 0] {
            if taken < data.len() {
                acc |= u32::from(data[taken]) << shift;
                taken += 1;
            }
        }
        data = &data[taken..];
        let mut buf = [0u8; 5];
        for slot in (0..5).rev() {
            buf[slot] = EN85[(acc % 85) as usize];
            acc /= 85;
        }
        out.extend_from_slice(&buf);
    }
}

fn deflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;
    let mut writer = crate::zlib::Writer::new(Vec::new(), -1);
    writer.write_all(data)?;
    writer.finish()
}

fn emit_binary_body(one: &[u8], two: &[u8], out: &mut Vec<u8>) {
    let compressed = match deflate(two) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    out.extend_from_slice(format!("literal {}\n", two.len()).as_bytes());
    let mut at = 0usize;
    while at < compressed.len() {
        let bytes = (compressed.len() - at).min(52);
        let header = if bytes <= 26 {
            b'A' + (bytes as u8) - 1
        } else {
            b'a' + (bytes as u8) - 26 - 1
        };
        out.push(header);
        encode_85(out, &compressed[at..at + bytes]);
        out.push(b'\n');
        at += bytes;
    }
    let _ = one;
}

fn rewrite_count(out: &mut Vec<u8>, count: usize) {
    match count {
        0 => out.extend_from_slice(b"0,0"),
        1 => out.push(b'1'),
        _ => out.extend_from_slice(format!("1,{count}").as_bytes()),
    }
}

fn count_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let mut count = data.iter().filter(|&&byte| byte == b'\n').count();
    if data.last() != Some(&b'\n') {
        count += 1;
    }
    count
}

fn emit_incomplete(out: &mut Vec<u8>, text: &[u8], marker: bool) {
    out.extend_from_slice(text);
    if marker {
        out.extend_from_slice(b"\n\\ No newline at end of file\n");
    }
}

fn emit_rewrite_lines(out: &mut Vec<u8>, prefix: u8, data: &[u8]) {
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        let line = &data[start..end];
        out.push(prefix);
        emit_incomplete(out, line, line.last() != Some(&b'\n'));
        start = end;
    }
}

fn emit_filepair_lines(out: &mut Vec<u8>, minus: &[u8], plus: &[u8]) {
    out.extend_from_slice(b"--- ");
    out.extend_from_slice(minus);
    if minus.contains(&b' ') {
        out.push(b'\t');
    }
    out.push(b'\n');
    out.extend_from_slice(b"+++ ");
    out.extend_from_slice(plus);
    if plus.contains(&b' ') {
        out.push(b'\t');
    }
    out.push(b'\n');
}

fn hunk_header_text(hunk: &xdiff::Hunk, out: &mut Vec<u8>) {
    out.extend_from_slice(b"@@ -");
    out.extend_from_slice(hunk.old_start.to_string().as_bytes());
    if hunk.old_count != 1 {
        out.extend_from_slice(format!(",{}", hunk.old_count).as_bytes());
    }
    out.extend_from_slice(b" +");
    out.extend_from_slice(hunk.new_start.to_string().as_bytes());
    if hunk.new_count != 1 {
        out.extend_from_slice(format!(",{}", hunk.new_count).as_bytes());
    }
    out.extend_from_slice(b" @@");
    if !hunk.func.is_empty() {
        out.push(b' ');
        out.extend_from_slice(&hunk.func);
    }
    out.push(b'\n');
}

#[allow(clippy::too_many_arguments)]
fn emit_text_diff(
    options: &Options,
    one: &FileSpec,
    two: &FileSpec,
    data1: &[u8],
    data2: &[u8],
    lbl0: &[u8],
    lbl1: &[u8],
    out: &mut Vec<u8>,
) -> Result<bool> {
    let emit_options = xdiff::EmitOptions {
        ctxlen: options.context,
        interhunkctxlen: options.interhunkcontext,
        funcnames: true,
        funccontext: false,
        find_func: None,
    };
    let hunks = xdiff::diff(data1, data2, options.xdl_flags, &emit_options);
    let _ = (one, two);
    if hunks.is_empty() {
        return Ok(false);
    }
    emit_filepair_lines(out, lbl0, lbl1);
    for hunk in &hunks {
        hunk_header_text(hunk, out);
        for line in &hunk.lines {
            let prefix = match line.kind {
                xdiff::LineKind::Context => b' ',
                xdiff::LineKind::Delete => b'-',
                xdiff::LineKind::Insert => b'+',
            };
            out.push(prefix);
            let marker = line.text.last() != Some(&b'\n');
            emit_incomplete(out, &line.text, marker);
        }
    }
    Ok(true)
}

/// Emits one file pair as a patch. Returns whether `found_changes` should be set.
pub fn process_pair(
    options: &mut Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let odb = env.odb;
    let quote_path = env.quote_path;
    let one = &pair.one;
    let two = &pair.two;
    if (one.is_valid() && one.mode & S_IFMT == DIRECTORY)
        || (two.is_valid() && two.mode & S_IFMT == DIRECTORY)
    {
        return Ok(false);
    }
    if one.is_valid()
        && two.is_valid()
        && (one.mode ^ two.mode) & S_IFMT != 0
    {
        let hash = one.oid.kind();
        let mut delete = pair.clone();
        delete.two = FileSpec::absent(two.path.clone(), hash);
        delete.status = super::STATUS_DELETED;
        delete.score = 0;
        delete.renamed_pair = false;
        let mut add = pair.clone();
        add.one = FileSpec::absent(one.path.clone(), hash);
        add.status = super::STATUS_ADDED;
        add.score = 0;
        add.renamed_pair = false;
        let first = process_pair(options, &delete, env, out)?;
        let second = process_pair(options, &add, env, out)?;
        return Ok(first || second);
    }
    let (msg, mut must_show_header) = metainfo(options, pair, env)?;
    let (a_prefix, b_prefix) = prefixes(options);
    let name_a = if one.is_valid() { &one.path } else { &two.path };
    let name_b = if two.is_valid() { &two.path } else { &one.path };
    let a_one = quote_two(&a_prefix, strip_leading_slash(name_a), quote_path);
    let b_two = quote_two(&b_prefix, strip_leading_slash(name_b), quote_path);
    let lbl0 = if one.is_valid() { a_one.clone() } else { b"/dev/null".to_vec() };
    let lbl1 = if two.is_valid() { b_two.clone() } else { b"/dev/null".to_vec() };

    let mut header = Vec::new();
    let mut line = Vec::new();
    line.extend_from_slice(&options.line_prefix);
    line.extend_from_slice(b"diff --git ");
    line.extend_from_slice(&a_one);
    line.push(b' ');
    line.extend_from_slice(&b_two);
    line.push(b'\n');
    header.extend_from_slice(&line);

    let mut found_changes = false;
    if lbl0.first() == Some(&b'/') {
        line.clear();
        line.extend_from_slice(&options.line_prefix);
        line.extend_from_slice(format!("new file mode {:06o}\n", two.mode).as_bytes());
        header.extend_from_slice(&line);
        header.extend_from_slice(&msg);
        found_changes = true;
        must_show_header = true;
    } else if lbl1.first() == Some(&b'/') {
        line.clear();
        line.extend_from_slice(&options.line_prefix);
        line.extend_from_slice(format!("deleted file mode {:06o}\n", one.mode).as_bytes());
        header.extend_from_slice(&line);
        header.extend_from_slice(&msg);
        found_changes = true;
        must_show_header = true;
    } else {
        if one.mode != two.mode {
            line.clear();
            line.extend_from_slice(&options.line_prefix);
            line.extend_from_slice(format!("old mode {:06o}\n", one.mode).as_bytes());
            header.extend_from_slice(&line);
            line.clear();
            line.extend_from_slice(&options.line_prefix);
            line.extend_from_slice(format!("new mode {:06o}\n", two.mode).as_bytes());
            header.extend_from_slice(&line);
            found_changes = true;
            must_show_header = true;
        }
        header.extend_from_slice(&msg);
        if (one.mode ^ two.mode) & S_IFMT != 0 {
            return Ok(found_changes);
        }
    }

    let data1 = side_bytes(options, odb, one)?;
    let data2 = side_bytes(options, odb, two)?;
    let binary = !options.text && (xdiff::is_binary(&data1) || xdiff::is_binary(&data2));

    let complete_rewrite = pair.status == super::STATUS_MODIFIED && pair.score != 0;

    if binary {
        let mut header_written = false;
        if must_show_header {
            out.extend_from_slice(&header);
            header_written = true;
        }
        if data1 == data2 {
            return Ok(found_changes);
        }
        if !header_written {
            out.extend_from_slice(&header);
        }
        if options.binary {
            out.extend_from_slice(&options.line_prefix);
            out.extend_from_slice(b"GIT binary patch\n");
            emit_binary_body(&data1, &data2, out);
            emit_binary_body(&data2, &data1, out);
            return Ok(true);
        }
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b"Binary files ");
        out.extend_from_slice(&lbl0);
        out.extend_from_slice(b" and ");
        out.extend_from_slice(&lbl1);
        out.extend_from_slice(b" differ\n");
        return Ok(true);
    }

    if complete_rewrite {
        if must_show_header {
            out.extend_from_slice(&header);
        }
        emit_filepair_lines(out, &lbl0, &lbl1);
        let mut rewrite = Vec::new();
        rewrite.extend_from_slice(b"@@ -");
        rewrite_count(&mut rewrite, count_lines(&data1));
        rewrite.extend_from_slice(b" +");
        rewrite_count(&mut rewrite, count_lines(&data2));
        rewrite.extend_from_slice(b" @@\n");
        out.extend_from_slice(&rewrite);
        emit_rewrite_lines(out, b'-', &data1);
        emit_rewrite_lines(out, b'+', &data2);
        return Ok(true);
    }

    let mut pending = Vec::new();
    let emitted = {
        let mut body = Vec::new();
        let result = emit_text_diff(
            options,
            one,
            two,
            &data1,
            &data2,
            &lbl0,
            &lbl1,
            &mut body,
        )?;
        if result {
            pending.extend_from_slice(&body);
        }
        result
    };
    if emitted {
        out.extend_from_slice(&header);
        out.extend_from_slice(&pending);
        return Ok(true);
    }
    if must_show_header {
        out.extend_from_slice(&header);
        return Ok(true);
    }
    if found_changes {
        out.extend_from_slice(&header);
    }
    Ok(found_changes)
}
