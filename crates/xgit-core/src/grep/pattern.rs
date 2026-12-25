//! Compiling and matching grep patterns and boolean expressions.

use std::ops::Range;

use crate::regex::{self, Flags, LineStart, Regex, Syntax};
use crate::{Error, Result};

use super::{Expr, ExprNode, GrepContext, GrepOptions, HeaderField, Pattern, PatternToken, PatternType};

pub type CompiledPattern = Regex;

const REGEX_SPECIAL: &[u8] = b"$()*+.?[\\^{|";

fn is_regex_special(byte: u8) -> bool {
    REGEX_SPECIAL.contains(&byte)
}

fn is_fixed(text: &[u8]) -> bool {
    !text.iter().any(|&byte| is_regex_special(byte))
}

/// Upstream `basic_regex_quote_buf`.
fn quote_basic_regex(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0usize;
    if text.first() == Some(&b'^') {
        out.extend_from_slice(b"\\^");
        at += 1;
    }
    if text.get(at) == Some(&b'*') {
        out.push(b'*');
        at += 1;
    }
    while at < text.len() {
        let byte = text[at];
        at += 1;
        match byte {
            b'[' | b'.' | b'\\' | b'*' => {
                out.push(b'\\');
                out.push(byte);
            }
            b'$' => {
                if at == text.len() {
                    out.push(b'\\');
                }
                out.push(b'$');
            }
            _ => out.push(byte),
        }
    }
    out
}

fn compile_failed(pattern: &Pattern, error: &[u8]) -> Error {
    let mut message = Vec::new();
    if pattern.no != 0 {
        message.extend_from_slice(b"In '");
        if let Some(origin) = &pattern.origin {
            message.extend_from_slice(origin);
        }
        message.extend_from_slice(format!("' at {}, ", pattern.no).as_bytes());
    } else if let Some(origin) = &pattern.origin {
        message.extend_from_slice(origin);
        message.extend_from_slice(b", ");
    }
    message.push(b'\'');
    message.extend_from_slice(&pattern.text);
    message.extend_from_slice(b"': ");
    message.extend_from_slice(error);
    Error::Fatal(message)
}

fn compile_one(
    pattern: &mut Pattern,
    pattern_type: PatternType,
    word_regexp: bool,
    ignore_case: bool,
    utf8: bool,
) -> Result<()> {
    if pattern_type != PatternType::Pcre && pattern.text.contains(&0) {
        return Err(Error::fatal(
            "given pattern contains NULL byte (via -f <file>). This is only supported with -P under PCRE v2",
        ));
    }
    pattern.word_regexp = word_regexp;
    pattern.ignore_case = ignore_case;
    pattern.fixed = pattern_type == PatternType::Fixed;
    pattern.is_fixed = is_fixed(&pattern.text);
    if pattern.fixed || pattern.is_fixed {
        let quoted = quote_basic_regex(&pattern.text);
        let flags = Flags { ignore_case, newline: false, utf8 };
        match Regex::compile(&quoted, Syntax::Basic, flags) {
            Ok(compiled) => {
                pattern.compiled = Some(compiled);
                return Ok(());
            }
            Err(error) => return Err(compile_failure(pattern, error)),
        }
    }
    if pattern_type == PatternType::Pcre {
        return Err(Error::fatal(
            "cannot use Perl-compatible regexes when not compiled with USE_LIBPCRE",
        ));
    }
    let syntax = if pattern_type == PatternType::Ere { Syntax::Extended } else { Syntax::Basic };
    let flags = Flags { ignore_case, newline: true, utf8 };
    match Regex::compile(&pattern.text, syntax, flags) {
        Ok(compiled) => {
            pattern.compiled = Some(compiled);
            Ok(())
        }
        Err(error) => Err(compile_failure(pattern, error)),
    }
}

fn compile_failure(pattern: &Pattern, error: regex::CompileError) -> Error {
    match error {
        regex::CompileError::Invalid(text) => compile_failed(pattern, text.as_bytes()),
        regex::CompileError::Unsupported(text) => {
            Error::unsupported(format!("{text} in regular expression: {}", String::from_utf8_lossy(&pattern.text)))
        }
    }
}

/// Upstream `compile_grep_patterns`.
pub fn compile_patterns(options: &mut GrepOptions) -> Result<()> {
    if options.pattern_type == PatternType::Unspecified {
        options.pattern_type = if options.extended_regexp { PatternType::Ere } else { PatternType::Bre };
    }
    let pattern_type = options.pattern_type;
    let word_regexp = options.word_regexp;
    let ignore_case = options.ignore_case;
    let utf8 = options.utf8;
    for pattern in options.header_patterns.iter_mut() {
        compile_one(pattern, pattern_type, word_regexp, ignore_case, utf8)?;
    }
    let header_expr = prepare_header_patterns(options)?;
    let mut extended = false;
    for pattern in options.patterns.iter_mut() {
        match pattern.token {
            PatternToken::Pattern | PatternToken::PatternHead | PatternToken::PatternBody => {
                compile_one(pattern, pattern_type, word_regexp, ignore_case, utf8)?;
            }
            _ => extended = true,
        }
    }
    if !(options.all_match || options.no_body_match || header_expr.is_some()) && !extended {
        return Ok(());
    }
    let mut at = 0usize;
    if at < options.patterns.len() {
        options.expression = compile_pattern_expr(&options.patterns, &mut at)?;
    }
    if at < options.patterns.len() {
        let mut message = b"incomplete pattern expression group: ".to_vec();
        message.extend_from_slice(&options.patterns[at].text);
        return Err(Error::Fatal(message));
    }
    if options.no_body_match
        && let Some(expression) = options.expression.take()
    {
        options.expression = Some(Expr { node: ExprNode::Not(Box::new(expression)), hit: false });
    }
    let Some(header_expr) = header_expr else { return Ok(()) };
    let body = options.expression.take();
    let combined = match body {
        None => header_expr,
        Some(body) if options.all_match => splice_or(header_expr, body),
        Some(body) => Expr { node: ExprNode::Or(Box::new(body), Box::new(header_expr)), hit: false },
    };
    options.expression = Some(combined);
    options.all_match = true;
    Ok(())
}

fn prepare_header_patterns(options: &GrepOptions) -> Result<Option<Expr>> {
    if options.header_patterns.is_empty() {
        return Ok(None);
    }
    let mut header_expr: Option<Expr> = None;
    for field in [HeaderField::Author, HeaderField::Committer, HeaderField::Reflog] {
        let mut group: Option<Expr> = None;
        for (index, pattern) in options.header_patterns.iter().enumerate() {
            if pattern.token != PatternToken::PatternHead {
                return Err(Error::fatal("a non-header pattern in grep header list."));
            }
            if pattern.field != field {
                continue;
            }
            let atom = Expr { node: ExprNode::Atom { header: true, index }, hit: false };
            group = Some(match group {
                None => atom,
                Some(existing) => {
                    Expr { node: ExprNode::Or(Box::new(atom), Box::new(existing)), hit: false }
                }
            });
        }
        let Some(group) = group else { continue };
        let previous = header_expr.unwrap_or(Expr { node: ExprNode::True, hit: false });
        header_expr = Some(Expr { node: ExprNode::Or(Box::new(group), Box::new(previous)), hit: false });
    }
    Ok(header_expr)
}

fn splice_or(expr: Expr, body: Expr) -> Expr {
    let Expr { node, hit } = expr;
    match node {
        ExprNode::Or(left, right) => {
            if matches!(right.node, ExprNode::True) {
                Expr { node: ExprNode::Or(left, Box::new(body)), hit }
            } else {
                Expr { node: ExprNode::Or(left, Box::new(splice_or(*right, body))), hit }
            }
        }
        other => Expr { node: other, hit },
    }
}

fn compile_pattern_expr(patterns: &[Pattern], at: &mut usize) -> Result<Option<Expr>> {
    compile_pattern_or(patterns, at)
}

fn compile_pattern_atom(patterns: &[Pattern], at: &mut usize) -> Result<Option<Expr>> {
    let Some(pattern) = patterns.get(*at) else { return Ok(None) };
    match pattern.token {
        PatternToken::Pattern | PatternToken::PatternHead | PatternToken::PatternBody => {
            let expr = Expr { node: ExprNode::Atom { header: false, index: *at }, hit: false };
            *at += 1;
            Ok(Some(expr))
        }
        PatternToken::OpenParen => {
            *at += 1;
            let inner = compile_pattern_or(patterns, at)?;
            let Some(next) = patterns.get(*at) else {
                return Err(Error::fatal("unmatched ( for expression group"));
            };
            if next.token != PatternToken::CloseParen {
                return Err(Error::fatal("unmatched ( for expression group"));
            }
            *at += 1;
            Ok(inner)
        }
        _ => Ok(None),
    }
}

fn compile_pattern_not(patterns: &[Pattern], at: &mut usize) -> Result<Option<Expr>> {
    let Some(pattern) = patterns.get(*at) else { return Ok(None) };
    match pattern.token {
        PatternToken::Not => {
            if *at + 1 >= patterns.len() {
                return Err(Error::fatal("--not not followed by pattern expression"));
            }
            *at += 1;
            let inner = compile_pattern_not(patterns, at)?;
            let Some(inner) = inner else {
                return Err(Error::fatal("--not followed by non pattern expression"));
            };
            Ok(Some(Expr { node: ExprNode::Not(Box::new(inner)), hit: false }))
        }
        _ => compile_pattern_atom(patterns, at),
    }
}

fn compile_pattern_and(patterns: &[Pattern], at: &mut usize) -> Result<Option<Expr>> {
    let left = compile_pattern_not(patterns, at)?;
    let Some(pattern) = patterns.get(*at) else { return Ok(left) };
    if pattern.token != PatternToken::And {
        return Ok(left);
    }
    let Some(left) = left else {
        return Err(Error::fatal("--and not preceded by pattern expression"));
    };
    if *at + 1 >= patterns.len() {
        return Err(Error::fatal("--and not followed by pattern expression"));
    }
    *at += 1;
    let right = compile_pattern_and(patterns, at)?;
    let Some(right) = right else {
        return Err(Error::fatal("--and not followed by pattern expression"));
    };
    Ok(Some(Expr { node: ExprNode::And(Box::new(left), Box::new(right)), hit: false }))
}

fn compile_pattern_or(patterns: &[Pattern], at: &mut usize) -> Result<Option<Expr>> {
    let left = compile_pattern_and(patterns, at)?;
    let Some(pattern) = patterns.get(*at) else { return Ok(left) };
    if pattern.token == PatternToken::CloseParen {
        return Ok(left);
    }
    let Some(left) = left else { return Ok(None) };
    let right = compile_pattern_or(patterns, at)?;
    let Some(right) = right else {
        let mut message = b"not a pattern expression ".to_vec();
        message.extend_from_slice(&pattern.text);
        return Err(Error::Fatal(message));
    };
    Ok(Some(Expr { node: ExprNode::Or(Box::new(left), Box::new(right)), hit: false }))
}

fn word_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn find(pattern: &Pattern, line: &[u8], line_start: LineStart) -> Option<Range<usize>> {
    let compiled = pattern.compiled.as_ref()?;
    compiled.find(line, line_start).ok().flatten()
}

/// Upstream `headerless_match_one_pattern`.
pub(crate) fn headerless_match_one_pattern(
    pattern: &Pattern,
    start_line: &[u8],
    ctx: GrepContext,
    line_start: LineStart,
) -> Option<Range<usize>> {
    if pattern.token != PatternToken::Pattern
        && ((pattern.token == PatternToken::PatternHead) != (ctx == GrepContext::Head))
    {
        return None;
    }
    let mut offset = 0usize;
    let mut line_start = line_start;
    loop {
        let slice = &start_line[offset..];
        let found = find(pattern, slice, line_start);
        let mut hit = found.clone();
        if let Some(range) = found.as_ref()
            && pattern.word_regexp
        {
            let ok_start = range.start == 0 || !word_char(slice[range.start - 1]);
            let ok_end = range.end == slice.len() || !word_char(slice[range.end]);
            let nonempty = range.start != range.end;
            if !(ok_start && ok_end && nonempty) {
                hit = None;
                if range.start + offset + 1 < start_line.len() {
                    let mut next = offset + range.start + 1;
                    while next < start_line.len() && word_char(start_line[next - 1]) {
                        next += 1;
                    }
                    line_start = LineStart::No;
                    if next < start_line.len() {
                        offset = next;
                        continue;
                    }
                }
                return None;
            }
        }
        return hit.map(|range| (offset + range.start)..(offset + range.end));
    }
}

fn strip_timestamp(line: &[u8]) -> usize {
    let mut end = line.len();
    while end > 1 {
        end -= 1;
        if line[end] == b'>' {
            return end + 1;
        }
    }
    line.len()
}

fn match_one_pattern(
    pattern: &Pattern,
    line: &[u8],
    ctx: GrepContext,
    line_start: LineStart,
) -> Option<Range<usize>> {
    if pattern.token == PatternToken::PatternHead {
        let (label, len) = pattern.field.label();
        if !line.starts_with(label) {
            return None;
        }
        let rest = &line[len..];
        let end = match pattern.field {
            HeaderField::Author | HeaderField::Committer => strip_timestamp(rest),
            HeaderField::Reflog => rest.len(),
        };
        let found = headerless_match_one_pattern(pattern, &rest[..end], ctx, line_start)?;
        return Some((found.start + len)..(found.end + len));
    }
    headerless_match_one_pattern(pattern, line, ctx, line_start)
}

/// Upstream `clr_hit_marker`.
pub fn clear_hit_marker(expr: &mut Expr) {
    let mut current = expr;
    loop {
        current.hit = false;
        let ExprNode::Or(left, right) = &mut current.node else { return };
        left.hit = false;
        current = right;
    }
}

/// Upstream `chk_hit_marker`.
pub fn check_hit_marker(expr: &Expr) -> bool {
    let mut current = expr;
    loop {
        let ExprNode::Or(left, right) = &current.node else { return current.hit };
        if !left.hit {
            return false;
        }
        current = right;
    }
}

#[allow(clippy::too_many_arguments)]
fn match_expr_eval(
    patterns: &[Pattern],
    header_patterns: &[Pattern],
    expr: &mut Expr,
    body_hit: &mut bool,
    line: &[u8],
    ctx: GrepContext,
    col: &mut i64,
    icol: &mut i64,
    collect_hits: bool,
    columnnum: bool,
) -> bool {
    let mut result = false;
    match &mut expr.node {
        ExprNode::True => result = true,
        ExprNode::Atom { header, index } => {
            let pattern = if *header { &header_patterns[*index] } else { &patterns[*index] };
            if let Some(range) = match_one_pattern(pattern, line, ctx, LineStart::Yes) {
                result = true;
                let start = range.start as i64;
                if *col < 0 || start < *col {
                    *col = start;
                }
            }
            if pattern.token == PatternToken::PatternBody {
                *body_hit |= result;
            }
        }
        ExprNode::Not(inner) => {
            result = !match_expr_eval(
                patterns,
                header_patterns,
                inner,
                body_hit,
                line,
                ctx,
                icol,
                col,
                false,
                columnnum,
            );
        }
        ExprNode::And(left, right) => {
            result = match_expr_eval(
                patterns,
                header_patterns,
                left,
                body_hit,
                line,
                ctx,
                col,
                icol,
                false,
                columnnum,
            );
            if result || columnnum {
                result &= match_expr_eval(
                    patterns,
                    header_patterns,
                    right,
                    body_hit,
                    line,
                    ctx,
                    col,
                    icol,
                    false,
                    columnnum,
                );
            }
        }
        ExprNode::Or(left, right) => {
            if !(collect_hits || columnnum) {
                let left_hit = match_expr_eval(
                    patterns,
                    header_patterns,
                    left,
                    body_hit,
                    line,
                    ctx,
                    col,
                    icol,
                    false,
                    columnnum,
                );
                if left_hit {
                    return true;
                }
                return match_expr_eval(
                    patterns,
                    header_patterns,
                    right,
                    body_hit,
                    line,
                    ctx,
                    col,
                    icol,
                    false,
                    columnnum,
                );
            }
            let left_hit = match_expr_eval(
                patterns,
                header_patterns,
                left,
                body_hit,
                line,
                ctx,
                col,
                icol,
                false,
                columnnum,
            );
            if collect_hits {
                left.hit |= left_hit;
            }
            let right_hit = match_expr_eval(
                patterns,
                header_patterns,
                right,
                body_hit,
                line,
                ctx,
                col,
                icol,
                collect_hits,
                columnnum,
            );
            result = left_hit | right_hit;
        }
    }
    if collect_hits {
        expr.hit |= result;
    }
    result
}

/// Upstream `match_line`.
pub(crate) fn match_line(
    options: &mut GrepOptions,
    line: &[u8],
    ctx: GrepContext,
    col: &mut i64,
    icol: &mut i64,
    collect_hits: bool,
) -> bool {
    let columnnum = options.columnnum;
    if options.expression.is_some() {
        let GrepOptions { patterns, header_patterns, expression, body_hit, .. } = options;
        let Some(expr) = expression.as_mut() else { return false };
        return match_expr_eval(
            patterns,
            header_patterns,
            expr,
            body_hit,
            line,
            ctx,
            col,
            icol,
            collect_hits,
            columnnum,
        );
    }
    let mut hit = false;
    for pattern in &options.patterns {
        if let Some(range) = match_one_pattern(pattern, line, ctx, LineStart::Yes) {
            hit = true;
            if !columnnum {
                break;
            }
            let start = range.start as i64;
            if *col < 0 || start < *col {
                *col = start;
            }
        }
    }
    hit
}

/// Upstream `grep_next_match` over the header-aware pattern lists.
pub(crate) fn next_match_in(
    options: &GrepOptions,
    line: &[u8],
    ctx: GrepContext,
    line_start: LineStart,
) -> Option<Range<usize>> {
    let patterns: &[Pattern] = if ctx == GrepContext::Head {
        &options.header_patterns
    } else {
        &options.patterns
    };
    let mut best: Option<Range<usize>> = None;
    for pattern in patterns {
        if pattern.token == PatternToken::And
            || pattern.token == PatternToken::Or
            || pattern.token == PatternToken::Not
            || pattern.token == PatternToken::OpenParen
            || pattern.token == PatternToken::CloseParen
        {
            continue;
        }
        if ctx == GrepContext::Body && pattern.token == PatternToken::PatternHead {
            continue;
        }
        let Some(found) = headerless_match_one_pattern(pattern, line, ctx, line_start) else {
            continue;
        };
        match &best {
            None => best = Some(found),
            Some(current) => {
                if found.start < current.start
                    || (found.start == current.start && found.end > current.end)
                {
                    best = Some(found);
                }
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Environment;

    fn compile(
        kind: PatternType,
        word: bool,
        column: bool,
        entries: &[(PatternToken, &[u8])],
    ) -> GrepOptions {
        let mut options = GrepOptions::new(&Environment::default()).unwrap();
        options.pattern_type = kind;
        options.word_regexp = word;
        options.columnnum = column;
        for (token, text) in entries {
            super::super::append_pattern(&mut options, text, Some(b"test"), 0, *token);
        }
        compile_patterns(&mut options).unwrap();
        options
    }

    fn matches(options: &mut GrepOptions, line: &[u8]) -> (bool, i64) {
        let mut col = -1;
        let mut icol = -1;
        let hit = match_line(options, line, GrepContext::Body, &mut col, &mut icol, false);
        (hit, col)
    }

    #[test]
    fn patterns_split_on_newlines() {
        let mut options = GrepOptions::new(&Environment::default()).unwrap();
        super::super::append_pattern(
            &mut options,
            b"one\ntwo\n",
            Some(b"command line"),
            0,
            PatternToken::Pattern,
        );
        let texts: Vec<&[u8]> = options.patterns.iter().map(|p| p.text.as_slice()).collect();
        assert_eq!(texts, [&b"one"[..], b"two", b""]);
    }

    #[test]
    fn pattern_types_match_like_posix() {
        let mut bre = compile(PatternType::Bre, false, false, &[(PatternToken::Pattern, b"a+b*c")]);
        assert!(matches(&mut bre, b"a+bc").0);
        let mut ere = compile(PatternType::Ere, false, false, &[(PatternToken::Pattern, b"a+b*c")]);
        assert!(matches(&mut ere, b"abc").0);
        assert!(!matches(&mut ere, b"a+bc").0);
        let mut fixed =
            compile(PatternType::Fixed, false, false, &[(PatternToken::Pattern, b"a+b*c")]);
        assert!(matches(&mut fixed, b"a+b*c").0);
        assert!(!matches(&mut fixed, b"abc").0);
    }

    #[test]
    fn word_regexp_skips_partial_words_and_reports_the_earliest_column() {
        let mut options =
            compile(PatternType::Bre, true, true, &[(PatternToken::Pattern, b"mmap")]);
        assert_eq!(matches(&mut options, b"foo_mmap bar mmap"), (true, 13));
        assert_eq!(matches(&mut options, b"mmapx"), (false, -1));
    }

    #[test]
    fn expressions_combine_and_negate_patterns() {
        let entries: [(PatternToken, &[u8]); 4] = [
            (PatternToken::Pattern, b"foo mmap"),
            (PatternToken::And, b"--and"),
            (PatternToken::Not, b"--not"),
            (PatternToken::Pattern, b"bar_mmap"),
        ];
        let mut options = compile(PatternType::Bre, false, false, &entries);
        assert!(matches(&mut options, b"foo mmap bar").0);
        assert!(!matches(&mut options, b"foo mmap bar_mmap").0);
        let ors: [(PatternToken, &[u8]); 2] = [
            (PatternToken::Pattern, b"bar"),
            (PatternToken::Pattern, b"baz"),
        ];
        let mut options = compile(PatternType::Bre, false, true, &ors);
        assert_eq!(matches(&mut options, b"xx baz bar"), (true, 3));
        assert_eq!(matches(&mut options, b"xx baz"), (true, 3));
    }
}
