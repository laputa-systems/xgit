//! POSIX basic and extended regular expressions.
//!
//! Patterns are bytes, compiled to a small syntax tree and matched with leftmost-longest
//! semantics, as upstream Git's `regcomp`/`regexec` use for `git config` and every other
//! option that takes a regular expression. `newline` makes `^` and `$` match at line
//! boundaries and keeps `.` and negated classes from matching a newline.

use std::collections::{BTreeMap, BTreeSet};

/// Which regular expression dialect to parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    Basic,
    Extended,
}

#[derive(Clone, Debug)]
struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Debug)]
enum ClassItem {
    Byte(u8),
    Range(u8, u8),
    Named(&'static str),
}

#[derive(Clone, Debug)]
enum Node {
    Empty,
    Any,
    Start,
    End,
    Class(Class),
    Seq(Vec<usize>),
    Alt(Vec<usize>),
    Repeat { inner: usize, min: usize, max: Option<usize> },
}

/// A compiled regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    nodes: Vec<Node>,
    root: usize,
    ignore_case: bool,
    newline: bool,
}

impl Regex {
    /// Compiles `pattern` in `syntax`. The error is a short reason, like `regerror`.
    pub fn compile(
        pattern: &[u8],
        syntax: Syntax,
        ignore_case: bool,
        newline: bool,
    ) -> Result<Self, String> {
        let mut parser = Parser { pattern, at: 0, syntax, nodes: Vec::new() };
        let root = parser.parse_alt(None)?;
        if parser.at != pattern.len() {
            return Err(match pattern[parser.at] {
                b')' => "Unmatched ) or \\)".to_owned(),
                _ => "Invalid pattern".to_owned(),
            });
        }
        Ok(Self { nodes: parser.nodes, root, ignore_case, newline })
    }

    /// Whether the expression matches anywhere in `haystack`.
    pub fn is_match(&self, haystack: &[u8]) -> bool {
        self.find_from(haystack, 0).is_some()
    }

    /// The leftmost-longest match at or after `from`.
    pub fn find_from(&self, haystack: &[u8], from: usize) -> Option<(usize, usize)> {
        if from > haystack.len() {
            return None;
        }
        for start in from..=haystack.len() {
            let mut cache = BTreeMap::new();
            let ends = self.eval(self.root, haystack, start, &mut cache);
            if let Some(&end) = ends.iter().next_back() {
                return Some((start, end));
            }
        }
        None
    }

    /// The leftmost-longest match anywhere in `haystack`.
    pub fn find(&self, haystack: &[u8]) -> Option<(usize, usize)> {
        self.find_from(haystack, 0)
    }

    fn eval(
        &self,
        id: usize,
        haystack: &[u8],
        pos: usize,
        cache: &mut BTreeMap<(usize, usize), BTreeSet<usize>>,
    ) -> BTreeSet<usize> {
        if let Some(hit) = cache.get(&(id, pos)) {
            return hit.clone();
        }
        let result = match &self.nodes[id] {
            Node::Empty => BTreeSet::from([pos]),
            Node::Any => {
                let matches = pos < haystack.len() && !(self.newline && haystack[pos] == b'\n');
                if matches { BTreeSet::from([pos + 1]) } else { BTreeSet::new() }
            }
            Node::Start => {
                let matches = pos == 0 || (self.newline && haystack[pos - 1] == b'\n');
                if matches { BTreeSet::from([pos]) } else { BTreeSet::new() }
            }
            Node::End => {
                let matches = pos == haystack.len() || (self.newline && haystack[pos] == b'\n');
                if matches { BTreeSet::from([pos]) } else { BTreeSet::new() }
            }
            Node::Class(class) => {
                let matches = pos < haystack.len()
                    && !(self.newline && haystack[pos] == b'\n' && !class_allows_newline(class))
                    && class_matches(class, haystack[pos], self.ignore_case);
                if matches { BTreeSet::from([pos + 1]) } else { BTreeSet::new() }
            }
            Node::Seq(children) => {
                let mut current = BTreeSet::from([pos]);
                for &child in children {
                    let mut next = BTreeSet::new();
                    for &p in &current {
                        next.extend(self.eval(child, haystack, p, cache));
                    }
                    current = next;
                    if current.is_empty() {
                        break;
                    }
                }
                current
            }
            Node::Alt(children) => {
                let mut out = BTreeSet::new();
                for &child in children {
                    out.extend(self.eval(child, haystack, pos, cache));
                }
                out
            }
            Node::Repeat { inner, min, max } => {
                let mut frontier = BTreeSet::from([pos]);
                let mut out = BTreeSet::new();
                if *min == 0 {
                    out.insert(pos);
                }
                let mut count = 0usize;
                loop {
                    if max.is_some_and(|max| count >= max) {
                        break;
                    }
                    let mut next = BTreeSet::new();
                    for &p in &frontier {
                        next.extend(self.eval(*inner, haystack, p, cache));
                    }
                    if next.is_empty() {
                        break;
                    }
                    count += 1;
                    if count >= *min {
                        out.extend(next.iter().copied());
                    }
                    if next == frontier {
                        break;
                    }
                    frontier = next;
                }
                out
            }
        };
        cache.insert((id, pos), result.clone());
        result
    }
}

fn class_allows_newline(class: &Class) -> bool {
    class.negated || class.items.iter().any(|item| matches!(item, ClassItem::Named("space")))
}

fn class_matches(class: &Class, byte: u8, ignore_case: bool) -> bool {
    let one = |candidate: u8| {
        class.items.iter().any(|item| match item {
            ClassItem::Byte(want) => {
                want == &candidate
                    || (ignore_case && want.eq_ignore_ascii_case(&candidate) && want.is_ascii_alphabetic() && candidate.is_ascii_alphabetic())
            }
            ClassItem::Range(lo, hi) => {
                (*lo..=*hi).contains(&candidate)
                    || (ignore_case
                        && lo.is_ascii_alphabetic()
                        && hi.is_ascii_alphabetic()
                        && candidate.is_ascii_alphabetic()
                        && ((*lo..=*hi).contains(&candidate.to_ascii_uppercase())
                            || (*lo..=*hi).contains(&candidate.to_ascii_lowercase())))
            }
            ClassItem::Named(name) => named_matches(name, candidate),
        })
    };
    let mut matched = one(byte);
    if !matched && ignore_case && byte.is_ascii_alphabetic() {
        matched = one(byte ^ 0x20);
    }
    if class.negated { !matched } else { matched }
}

fn named_matches(name: &str, byte: u8) -> bool {
    match name {
        "alnum" => byte.is_ascii_alphanumeric(),
        "alpha" => byte.is_ascii_alphabetic(),
        "blank" => matches!(byte, b' ' | b'\t'),
        "cntrl" => byte.is_ascii_control(),
        "digit" => byte.is_ascii_digit(),
        "graph" => byte.is_ascii_graphic(),
        "lower" => byte.is_ascii_lowercase(),
        "print" => byte.is_ascii_graphic() || byte == b' ',
        "punct" => byte.is_ascii_punctuation(),
        "space" => matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'),
        "upper" => byte.is_ascii_uppercase(),
        "xdigit" => byte.is_ascii_hexdigit(),
        _ => false,
    }
}

struct Parser<'a> {
    pattern: &'a [u8],
    at: usize,
    syntax: Syntax,
    nodes: Vec<Node>,
}

impl Parser<'_> {
    fn push(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn peek(&self) -> Option<u8> {
        self.pattern.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.pattern.get(self.at + offset).copied()
    }

    fn parse_alt(&mut self, stop: Option<u8>) -> Result<usize, String> {
        let mut branches = vec![self.parse_seq(stop)?];
        loop {
            if self.syntax == Syntax::Extended && self.peek() == Some(b'|') {
                self.at += 1;
                branches.push(self.parse_seq(stop)?);
                continue;
            }
            if self.syntax == Syntax::Basic
                && self.peek() == Some(b'\\')
                && self.peek_at(1) == Some(b'|')
            {
                self.at += 2;
                branches.push(self.parse_seq(stop)?);
                continue;
            }
            break;
        }
        if branches.len() == 1 {
            Ok(branches[0])
        } else {
            Ok(self.push(Node::Alt(branches)))
        }
    }

    fn at_branch_end(&self, stop: Option<u8>) -> bool {
        let Some(byte) = self.peek() else { return true };
        match stop {
            Some(stop) if byte == stop => return true,
            _ => {}
        }
        match self.syntax {
            Syntax::Extended => matches!(byte, b'|' | b')'),
            Syntax::Basic => byte == b'\\' && matches!(self.peek_at(1), Some(b'|' | b')')),
        }
    }

    fn parse_seq(&mut self, stop: Option<u8>) -> Result<usize, String> {
        let mut parts = Vec::new();
        loop {
            if self.at_branch_end(stop) {
                break;
            }
            if let Some(part) = self.parse_piece(stop)? {
                parts.push(part);
            } else {
                break;
            }
        }
        match parts.len() {
            0 => Ok(self.push(Node::Empty)),
            1 => Ok(parts[0]),
            _ => Ok(self.push(Node::Seq(parts))),
        }
    }

    fn parse_piece(&mut self, stop: Option<u8>) -> Result<Option<usize>, String> {
        let first = self.at == 0 || self.prev_is_group_start();
        let Some(mut atom) = self.parse_atom(stop, first)? else { return Ok(None) };
        loop {
            let quantifier = self.parse_quantifier();
            match quantifier {
                Some((min, max)) => {
                    atom = self.push(Node::Repeat { inner: atom, min, max });
                }
                None => {
                    let bad_interval = match self.syntax {
                        Syntax::Extended => {
                            self.peek() == Some(b'{')
                                && self.peek_at(1).is_some_and(|byte| byte.is_ascii_digit())
                        }
                        Syntax::Basic => {
                            self.peek() == Some(b'\\')
                                && self.peek_at(1) == Some(b'{')
                                && self.peek_at(2).is_some_and(|byte| byte.is_ascii_digit())
                        }
                    };
                    if bad_interval {
                        return Err("Invalid pattern".to_owned());
                    }
                    break;
                }
            }
        }
        Ok(Some(atom))
    }

    fn prev_is_group_start(&self) -> bool {
        match self.syntax {
            Syntax::Extended => self.at > 0 && self.pattern[self.at - 1] == b'(',
            Syntax::Basic => {
                self.at >= 2 && self.pattern[self.at - 2] == b'\\' && self.pattern[self.at - 1] == b'('
            }
        }
    }

    fn parse_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        let byte = self.peek()?;
        match byte {
            b'*' => {
                self.at += 1;
                Some((0, None))
            }
            b'+' if self.syntax == Syntax::Extended => {
                self.at += 1;
                Some((1, None))
            }
            b'?' if self.syntax == Syntax::Extended => {
                self.at += 1;
                Some((0, Some(1)))
            }
            b'{' if self.syntax == Syntax::Extended => {
                let saved = self.at;
                self.at += 1;
                match self.parse_interval() {
                    Some(interval) => Some(interval),
                    None => {
                        self.at = saved;
                        None
                    }
                }
            }
            b'\\' if self.syntax == Syntax::Basic => match self.peek_at(1)? {
                b'+' => {
                    self.at += 2;
                    Some((1, None))
                }
                b'?' => {
                    self.at += 2;
                    Some((0, Some(1)))
                }
                b'{' => {
                    let saved = self.at;
                    self.at += 2;
                    match self.parse_interval() {
                        Some(interval) => Some(interval),
                        None => {
                            self.at = saved;
                            None
                        }
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn parse_interval(&mut self) -> Option<(usize, Option<usize>)> {
        let start = self.at;
        let mut min = 0usize;
        let mut have_min = false;
        while let Some(byte) = self.peek().filter(u8::is_ascii_digit) {
            min = min.saturating_mul(10).saturating_add(usize::from(byte - b'0'));
            have_min = true;
            self.at += 1;
        }
        let max = if self.peek() == Some(b',') {
            self.at += 1;
            let mut value = 0usize;
            let mut have_max = false;
            while let Some(byte) = self.peek().filter(u8::is_ascii_digit) {
                value = value.saturating_mul(10).saturating_add(usize::from(byte - b'0'));
                have_max = true;
                self.at += 1;
            }
            if !have_min && !have_max {
                self.at = start;
                return None;
            }
            have_max.then_some(value)
        } else {
            if !have_min {
                self.at = start;
                return None;
            }
            Some(min)
        };
        match self.syntax {
            Syntax::Extended => {
                if self.peek() != Some(b'}') {
                    self.at = start;
                    return None;
                }
                self.at += 1;
            }
            Syntax::Basic => {
                if self.peek() != Some(b'\\') || self.peek_at(1) != Some(b'}') {
                    self.at = start;
                    return None;
                }
                self.at += 2;
            }
        }
        if max.is_some_and(|max| max < min) {
            return None;
        }
        Some((min, max))
    }

    fn parse_atom(&mut self, stop: Option<u8>, first: bool) -> Result<Option<usize>, String> {
        let Some(byte) = self.peek() else { return Ok(None) };
        match self.syntax {
            Syntax::Extended => match byte {
                b'(' => {
                    self.at += 1;
                    let inner = self.parse_alt(Some(b')'))?;
                    if self.peek() != Some(b')') {
                        return Err("Unmatched ( or \\(".to_owned());
                    }
                    self.at += 1;
                    Ok(Some(inner))
                }
                b'[' => Ok(Some(self.parse_class()?)),
                b'.' => {
                    self.at += 1;
                    Ok(Some(self.push(Node::Any)))
                }
                b'^' => {
                    self.at += 1;
                    Ok(Some(self.push(Node::Start)))
                }
                b'$' => {
                    self.at += 1;
                    Ok(Some(self.push(Node::End)))
                }
                b'\\' => {
                    self.at += 1;
                    let Some(escaped) = self.peek() else {
                        return Err("Trailing backslash".to_owned());
                    };
                    self.at += 1;
                    Ok(Some(self.literal(escaped)))
                }
                b'*' | b'+' | b'?' => Err("Invalid preceding regular expression".to_owned()),
                b'|' | b')' => Ok(None),
                _ => {
                    if stop == Some(byte) {
                        return Ok(None);
                    }
                    self.at += 1;
                    Ok(Some(self.literal(byte)))
                }
            },
            Syntax::Basic => match byte {
                b'[' => Ok(Some(self.parse_class()?)),
                b'.' => {
                    self.at += 1;
                    Ok(Some(self.push(Node::Any)))
                }
                b'^' if first => {
                    self.at += 1;
                    Ok(Some(self.push(Node::Start)))
                }
                b'$' if self.dollar_is_anchor() => {
                    self.at += 1;
                    Ok(Some(self.push(Node::End)))
                }
                b'\\' => {
                    let next = self.peek_at(1).ok_or_else(|| "Trailing backslash".to_owned())?;
                    match next {
                        b'(' => {
                            self.at += 2;
                            let inner = self.parse_alt(Some(b')'))?;
                            if !(self.peek() == Some(b'\\') && self.peek_at(1) == Some(b')')) {
                                return Err("Unmatched ( or \\(".to_owned());
                            }
                            self.at += 2;
                            Ok(Some(inner))
                        }
                        b')' | b'|' | b'}' => Ok(None),
                        b'{' => {
                            if first {
                                self.at += 2;
                                Ok(Some(self.literal(b'{')))
                            } else {
                                Ok(None)
                            }
                        }
                        b'+' | b'?' if !first => Ok(None),
                        b'1'..=b'9' => Err("Back references are not supported".to_owned()),
                        _ => {
                            self.at += 2;
                            Ok(Some(self.literal(next)))
                        }
                    }
                }
                _ => {
                    if stop == Some(byte) {
                        return Ok(None);
                    }
                    self.at += 1;
                    Ok(Some(self.literal(byte)))
                }
            },
        }
    }

    fn dollar_is_anchor(&self) -> bool {
        match self.peek_at(1) {
            None => true,
            Some(b'\\') => matches!(self.peek_at(2), Some(b')' | b'|')),
            _ => false,
        }
    }

    fn literal(&mut self, byte: u8) -> usize {
        self.push(Node::Class(Class { negated: false, items: vec![ClassItem::Byte(byte)] }))
    }

    fn parse_class(&mut self) -> Result<usize, String> {
        let start = self.at;
        self.at += 1;
        let mut negated = false;
        if self.peek() == Some(b'^') {
            negated = true;
            self.at += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(byte) = self.peek() else {
                return Err("Brackets ([ ]) not balanced".to_owned());
            };
            if byte == b']' && !first {
                self.at += 1;
                break;
            }
            first = false;
            if byte == b'[' && self.peek_at(1) == Some(b':') {
                let rest = &self.pattern[self.at + 2..];
                let Some(end) = rest.windows(2).position(|window| window == b":]") else {
                    return Err("Invalid character class name".to_owned());
                };
                let name = &rest[..end];
                let name = std::str::from_utf8(name).map_err(|_| "Invalid character class name".to_owned())?;
                if !matches!(
                    name,
                    "alnum"
                        | "alpha"
                        | "blank"
                        | "cntrl"
                        | "digit"
                        | "graph"
                        | "lower"
                        | "print"
                        | "punct"
                        | "space"
                        | "upper"
                        | "xdigit"
                ) {
                    return Err("Invalid character class name".to_owned());
                }
                let static_name = match name {
                    "alnum" => "alnum",
                    "alpha" => "alpha",
                    "blank" => "blank",
                    "cntrl" => "cntrl",
                    "digit" => "digit",
                    "graph" => "graph",
                    "lower" => "lower",
                    "print" => "print",
                    "punct" => "punct",
                    "space" => "space",
                    "upper" => "upper",
                    _ => "xdigit",
                };
                items.push(ClassItem::Named(static_name));
                self.at += 2 + end + 2;
                continue;
            }
            let byte_start = self.at;
            let lo = self.escaped_class_byte()?;
            if self.peek() == Some(b'-')
                && self.peek_at(1).is_some()
                && self.peek_at(1) != Some(b']')
            {
                self.at += 1;
                let hi = self.escaped_class_byte()?;
                if hi < lo {
                    return Err("Invalid range end".to_owned());
                }
                items.push(ClassItem::Range(lo, hi));
            } else {
                if byte_start == self.at {
                    self.at += 1;
                }
                items.push(ClassItem::Byte(lo));
            }
        }
        if items.is_empty() {
            return Err("Invalid bracket expression".to_owned());
        }
        let _ = start;
        Ok(self.push(Node::Class(Class { negated, items })))
    }

    fn escaped_class_byte(&mut self) -> Result<u8, String> {
        let Some(byte) = self.peek() else {
            return Err("Brackets ([ ]) not balanced".to_owned());
        };
        if byte == b'\\' && self.syntax == Syntax::Extended
            && let Some(next) = self.peek_at(1)
        {
            self.at += 2;
            return Ok(next);
        }
        self.at += 1;
        Ok(byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ere(pattern: &str) -> Regex {
        Regex::compile(pattern.as_bytes(), Syntax::Extended, false, true).expect("valid pattern")
    }

    fn bre(pattern: &str) -> Regex {
        Regex::compile(pattern.as_bytes(), Syntax::Basic, false, true).expect("valid pattern")
    }

    #[test]
    fn extended_alternation_groups_and_anchors() {
        let re = ere("a|^b");
        assert_eq!(re.find_from(b"ab", 0), Some((0, 1)));
        assert_eq!(re.find_from(b"ab", 1), None);
        assert!(ere("^(foo|bar)+$").is_match(b"foobarfoo"));
        assert_eq!(ere("^b$").find(b"a\nb\nc"), Some((2, 3)));
    }

    #[test]
    fn quantifiers_and_classes() {
        assert!(ere("val[0-9]").is_match(b"val4"));
        assert!(!ere("val[0-9]").is_match(b"valx"));
        assert_eq!(ere("o+").find(b"foo"), Some((1, 3)));
        assert_eq!(ere("a{2,3}b").find(b"xaaab"), Some((1, 5)));
        assert!(ere("[[:alpha:]]+").is_match(b"123abc"));
        assert!(ere("[^a]").is_match(b"ba"));
        assert!(!ere("^$").is_match(b"x"));
    }

    #[test]
    fn ignore_case_folds_letters_and_ranges() {
        let re = Regex::compile(b"abc[a-c]", Syntax::Extended, true, false).expect("compile");
        assert!(re.is_match(b"ABCb"));
        assert!(!re.is_match(b"ABDd"));
    }

    #[test]
    fn basic_groups_intervals_and_anchors() {
        let re = bre("^a\\(bc\\)\\{2\\}$");
        assert!(re.is_match(b"abcbc"));
        assert!(!re.is_match(b"abc"));
        assert!(bre("a*").is_match(b"bbb"));
        assert!(bre("^$").is_match(b""));
        assert!(bre("[[:digit:]]\\{2\\}").is_match(b"42"));
    }

    #[test]
    fn errors_are_reported() {
        assert!(Regex::compile(b"(", Syntax::Extended, false, false).is_err());
        assert!(Regex::compile(b"[abc", Syntax::Extended, false, false).is_err());
        assert!(Regex::compile(b"a\\", Syntax::Extended, false, false).is_err());
        assert!(Regex::compile(b"a{3,2}", Syntax::Extended, false, false).is_err());
    }

    #[test]
    fn dot_respects_newline_when_requested() {
        let with = Regex::compile(b".", Syntax::Extended, false, true).expect("compile");
        assert_eq!(with.find(b"\na"), Some((1, 2)));
        let without = Regex::compile(b".", Syntax::Extended, false, false).expect("compile");
        assert_eq!(without.find(b"\n"), Some((0, 1)));
    }
}
