//! Patterns as trees.

use super::{CompileError, Flags, Syntax};

/// Upstream's platforms agree on counts up to this, `RE_DUP_MAX` in POSIX.
const MAX_COUNT: u32 = 255;
const MAX_DEPTH: usize = 250;

/// A set of characters: code points in a UTF-8 locale, otherwise bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CharSet {
    pub(super) ranges: Vec<(u32, u32)>,
    pub(super) classes: Vec<Class>,
    pub(super) negated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Class {
    Alnum,
    Alpha,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Xdigit,
}

impl Class {
    fn from_name(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"alnum" => Self::Alnum,
            b"alpha" => Self::Alpha,
            b"blank" => Self::Blank,
            b"cntrl" => Self::Cntrl,
            b"digit" => Self::Digit,
            b"graph" => Self::Graph,
            b"lower" => Self::Lower,
            b"print" => Self::Print,
            b"punct" => Self::Punct,
            b"space" => Self::Space,
            b"upper" => Self::Upper,
            b"xdigit" => Self::Xdigit,
            _ => return None,
        })
    }
}

pub(super) type NodeId = usize;

#[derive(Clone, Debug)]
pub(super) enum Node {
    Empty,
    Set(CharSet),
    LineStart,
    LineEnd,
    Group(usize, NodeId),
    Concat(Vec<NodeId>),
    Alternate(Vec<NodeId>),
    Repeat { node: NodeId, min: u32, max: Option<u32> },
    /// The text of the group with this number, counted from 1.
    BackReference(usize),
}

#[derive(Debug)]
pub(super) struct Tree {
    pub(super) nodes: Vec<Node>,
    pub(super) root: NodeId,
    pub(super) has_back_references: bool,
}

/// How a node can match without taking a character, from the least to the most demanding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EmptyMatch {
    Never,
    Anywhere,
    AtAnchor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Char(u32),
    Any,
    Bracket,
    Open,
    Close,
    Bar,
    LineStart,
    LineEnd,
    Star,
    Plus,
    Question,
    Brace,
    BackReference(usize),
}

pub(super) fn parse(pattern: &[u8], syntax: Syntax, flags: Flags) -> Result<Tree, CompileError> {
    let mut parser = Parser { pattern, at: 0, syntax, flags, nodes: Vec::new(), empty_matches: Vec::new(), depth: 0, groups: 0, closed: Vec::new(), back: false };
    if pattern.is_empty() {
        return Err(CompileError::Invalid("empty (sub)expression"));
    }
    let root = parser.alternation()?;
    if parser.at < pattern.len() {
        return Err(CompileError::Invalid("parentheses not balanced"));
    }
    Ok(Tree { nodes: parser.nodes, root, has_back_references: parser.back })
}

struct Parser<'p> {
    pattern: &'p [u8],
    at: usize,
    syntax: Syntax,
    flags: Flags,
    nodes: Vec<Node>,
    /// For each of `nodes`.
    empty_matches: Vec<EmptyMatch>,
    depth: usize,
    groups: usize,
    /// The groups a back-reference may name.
    closed: Vec<usize>,
    back: bool,
}

impl Parser<'_> {
    fn add(&mut self, node: Node) -> NodeId {
        self.empty_matches.push(self.empty_match(&node));
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn empty_match(&self, node: &Node) -> EmptyMatch {
        let of = |id: &NodeId| self.empty_matches[*id];
        match node {
            Node::Set(_) => EmptyMatch::Never,
            Node::Empty | Node::BackReference(_) | Node::Repeat { min: 0, .. } => EmptyMatch::Anywhere,
            Node::LineStart | Node::LineEnd => EmptyMatch::AtAnchor,
            Node::Group(_, node) | Node::Repeat { node, .. } => of(node),
            Node::Concat(items) if items.iter().any(|item| of(item) == EmptyMatch::Never) => EmptyMatch::Never,
            Node::Concat(nodes) | Node::Alternate(nodes) => nodes.iter().map(of).max().unwrap_or(EmptyMatch::Anywhere),
        }
    }

    fn byte(&self, offset: usize) -> Option<u8> {
        self.pattern.get(self.at + offset).copied()
    }

    /// The character at an offset and its length.
    fn char_at(&self, offset: usize) -> Result<Option<(u32, usize)>, CompileError> {
        match decode(self.pattern.get(self.at + offset..).unwrap_or_default(), self.flags.utf8) {
            Some((None, _)) => Err(CompileError::Invalid("illegal byte sequence")),
            Some((Some(char), length)) => Ok(Some((char, length))),
            None => Ok(None),
        }
    }

    /// The next token and its length. `is_first`: nothing but an anchor stands before it in its
    /// branch, which decides what some characters mean in basic expressions.
    fn token(&self, is_first: bool) -> Result<Option<(Token, usize)>, CompileError> {
        let Some((char, length)) = self.char_at(0)? else { return Ok(None) };
        let is_extended = self.syntax == Syntax::Extended;
        let token = match self.pattern[self.at] {
            b'\\' => return self.escape(is_first).map(Some),
            b'.' => Token::Any,
            b'[' => Token::Bracket,
            b'*' if is_extended || !is_first => Token::Star,
            b'^' if is_extended || self.starts_branch() => Token::LineStart,
            b'$' if is_extended || self.ends_branch() => Token::LineEnd,
            b'(' if is_extended => Token::Open,
            b')' if is_extended && self.depth > 0 => Token::Close,
            b'|' if is_extended => Token::Bar,
            b'+' if is_extended => Token::Plus,
            b'?' if is_extended => Token::Question,
            b'{' if is_extended => match self.byte(1) {
                Some(b'0'..=b'9') => Token::Brace,
                Some(b',') => return Err(CompileError::Unsupported("{, without a lower bound")),
                _ => Token::Char(char),
            },
            _ => Token::Char(char),
        };
        Ok(Some((token, length)))
    }

    fn escape(&self, is_first: bool) -> Result<(Token, usize), CompileError> {
        let Some((char, length)) = self.char_at(1)? else {
            return Err(CompileError::Invalid("trailing backslash (\\)"));
        };
        let is_basic = self.syntax == Syntax::Basic;
        let token = match self.pattern[self.at + 1] {
            b'(' if is_basic => Token::Open,
            b')' if is_basic => Token::Close,
            b'|' if is_basic => Token::Bar,
            b'{' if is_basic && self.byte(2) == Some(b',') => {
                return Err(CompileError::Unsupported("\\{, without a lower bound"));
            }
            b'{' if is_basic => Token::Brace,
            b'+' | b'?' if is_basic && is_first => {
                return Err(CompileError::Unsupported("\\+ or \\? with nothing to repeat"));
            }
            b'+' if is_basic => Token::Plus,
            b'?' if is_basic => Token::Question,
            digit @ b'1'..=b'9' if is_basic => Token::BackReference(usize::from(digit - b'0')),
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'<' | b'>' | b'`' | b'\'') => {
                return Err(CompileError::Unsupported("a backslash before a letter, digit, <, >, ` or '"));
            }
            _ => Token::Char(char),
        };
        Ok((token, 1 + length))
    }

    fn starts_branch(&self) -> bool {
        let before = &self.pattern[..self.at];
        before.is_empty() || (is_escaped_operator(before) && (before.ends_with(b"\\(") || before.ends_with(b"\\|")))
    }

    fn ends_branch(&self) -> bool {
        matches!((self.byte(1), self.byte(2)), (None, _) | (Some(b'\\'), Some(b')' | b'|')))
    }

    fn alternation(&mut self) -> Result<NodeId, CompileError> {
        let mut branches = Vec::new();
        loop {
            branches.push(self.branch()?);
            match self.token(true)? {
                Some((Token::Bar, length)) => self.at += length,
                _ => break,
            }
        }
        Ok(if branches.len() == 1 { branches[0] } else { self.add(Node::Alternate(branches)) })
    }

    /// Reads up to `|`, the end of the group or the end of the pattern.
    fn branch(&mut self) -> Result<NodeId, CompileError> {
        let mut items = Vec::new();
        let mut only_anchor = true;
        while let Some((token, length)) = self.token(only_anchor)? {
            if matches!(token, Token::Bar | Token::Close) {
                break;
            }
            self.at += length;
            let is_anchor = matches!(token, Token::LineStart | Token::LineEnd);
            let item = self.atom(token)?;
            only_anchor &= token == Token::LineStart;
            let item = if is_anchor && self.syntax == Syntax::Basic { item } else { self.repeated(item, is_anchor)? };
            items.push(item);
        }
        match items.len() {
            0 if self.byte(0) == Some(b'\\') && self.byte(1) == Some(b'|') => {
                Err(CompileError::Unsupported("a branch that starts with \\|"))
            }
            0 => Err(CompileError::Invalid("empty (sub)expression")),
            1 => Ok(items[0]),
            _ => Ok(self.add(Node::Concat(items))),
        }
    }

    fn atom(&mut self, token: Token) -> Result<NodeId, CompileError> {
        let node = match token {
            Token::Char(char) => Node::Set(CharSet { ranges: vec![(char, char)], ..CharSet::default() }),
            Token::Any => {
                let ranges = if self.flags.newline { vec![(10, 10)] } else { Vec::new() };
                Node::Set(CharSet { ranges, negated: true, ..CharSet::default() })
            }
            Token::Bracket => Node::Set(self.bracket()?),
            Token::LineStart => Node::LineStart,
            Token::LineEnd => Node::LineEnd,
            Token::Open => return self.group(),
            Token::BackReference(group) => {
                if !self.closed.contains(&group) {
                    return Err(CompileError::Invalid("invalid backreference number"));
                }
                self.back = true;
                Node::BackReference(group)
            }
            Token::Star | Token::Plus | Token::Question | Token::Brace | Token::Bar | Token::Close => {
                return Err(CompileError::Invalid("repetition-operator operand invalid"));
            }
        };
        Ok(self.add(node))
    }

    fn group(&mut self) -> Result<NodeId, CompileError> {
        if self.depth == MAX_DEPTH {
            return Err(CompileError::Unsupported("groups nested this deep"));
        }
        self.depth += 1;
        self.groups += 1;
        let number = self.groups;
        let inner = match self.token(true)? {
            Some((Token::Close, _)) => self.add(Node::Empty),
            _ => self.alternation()?,
        };
        let Some((Token::Close, length)) = self.token(true)? else {
            return Err(CompileError::Invalid("parentheses not balanced"));
        };
        self.at += length;
        self.depth -= 1;
        self.closed.push(number);
        Ok(self.add(Node::Group(number, inner)))
    }

    fn repeated(&mut self, node: NodeId, is_anchor: bool) -> Result<NodeId, CompileError> {
        let Some((min, max)) = self.repetition()? else { return Ok(node) };
        if is_anchor || self.repetition()?.is_some() {
            return Err(CompileError::Invalid("repetition-operator operand invalid"));
        }
        if min == 0 && self.empty_matches[node] == EmptyMatch::AtAnchor {
            return Err(CompileError::Unsupported("an optional group that can match just an anchor"));
        }
        Ok(self.add(Node::Repeat { node, min, max }))
    }

    fn repetition(&mut self) -> Result<Option<(u32, Option<u32>)>, CompileError> {
        let Some((token, length)) = self.token(false)? else { return Ok(None) };
        let bounds = match token {
            Token::Star => (0, None),
            Token::Plus => (1, None),
            Token::Question => (0, Some(1)),
            Token::Brace => {
                self.at += length;
                return self.interval().map(Some);
            }
            _ => return Ok(None),
        };
        self.at += length;
        Ok(Some(bounds))
    }

    /// Reads the counts after `{` and the closing brace.
    fn interval(&mut self) -> Result<(u32, Option<u32>), CompileError> {
        let invalid = CompileError::Invalid("invalid repetition count(s)");
        let min = self.count()?.ok_or(invalid)?;
        let max = if self.byte(0) == Some(b',') {
            self.at += 1;
            self.count()?
        } else {
            Some(min)
        };
        let end: &[u8] = if self.syntax == Syntax::Basic { b"\\}" } else { b"}" };
        if !self.pattern[self.at..].starts_with(end) || max.is_some_and(|max| max < min) {
            return Err(invalid);
        }
        self.at += end.len();
        Ok((min, max))
    }

    fn count(&mut self) -> Result<Option<u32>, CompileError> {
        let mut count = None;
        while let Some(digit @ b'0'..=b'9') = self.byte(0) {
            let value = count.unwrap_or(0) * 10 + u32::from(digit - b'0');
            if value > MAX_COUNT {
                return Err(CompileError::Invalid("invalid repetition count(s)"));
            }
            count = Some(value);
            self.at += 1;
        }
        Ok(count)
    }

    /// Reads a bracket expression after its `[`.
    fn bracket(&mut self) -> Result<CharSet, CompileError> {
        let mut set = CharSet::default();
        if self.byte(0) == Some(b'^') {
            set.negated = true;
            self.at += 1;
            if self.flags.newline {
                set.ranges.push((10, 10));
            }
        }
        let mut is_first = true;
        loop {
            if self.byte(0) == Some(b']') && !is_first {
                self.at += 1;
                return Ok(set);
            }
            is_first = false;
            if self.byte(0) == Some(b'[') && self.byte(1) == Some(b':') {
                let name = self.bracket_name(b':')?;
                if matches!(name, b"<" | b">") {
                    return Err(CompileError::Unsupported("[[:<:]] or [[:>:]]"));
                }
                set.classes.push(Class::from_name(name).ok_or(CompileError::Invalid("invalid character class"))?);
                self.refuse_range("invalid character range")?;
                continue;
            }
            let (low, is_equivalence) = self.bracket_char()?;
            if self.byte(0) != Some(b'-') || matches!(self.byte(1), Some(b']') | None) {
                set.ranges.push((low, low));
                continue;
            }
            self.at += 1;
            let is_class = self.byte(0) == Some(b'[') && self.byte(1) == Some(b':');
            if is_equivalence || is_class {
                return Err(CompileError::Invalid("invalid character range"));
            }
            let (high, is_equivalence) = self.bracket_char()?;
            if is_equivalence || high < low {
                return Err(CompileError::Invalid("invalid character range"));
            }
            set.ranges.push((low, high));
            self.refuse_range("invalid character range")?;
        }
    }

    /// A class or a range cannot start a range.
    fn refuse_range(&self, reason: &'static str) -> Result<(), CompileError> {
        if self.byte(0) == Some(b'-') && self.byte(1) != Some(b']') {
            return Err(CompileError::Invalid(reason));
        }
        Ok(())
    }

    /// One character, `[.x.]` or `[=x=]`, and whether it was the last.
    fn bracket_char(&mut self) -> Result<(u32, bool), CompileError> {
        if self.byte(0) == Some(b'[')
            && let Some(kind @ (b'.' | b'=')) = self.byte(1)
        {
            let utf8 = self.flags.utf8;
            let name = self.bracket_name(kind)?;
            return match decode(name, utf8) {
                Some((Some(char), length)) if length == name.len() => Ok((char, kind == b'=')),
                _ => Err(CompileError::Unsupported("a collating symbol of more than one character")),
            };
        }
        let Some((char, length)) = self.char_at(0)? else {
            return Err(CompileError::Invalid("brackets ([ ]) not balanced"));
        };
        self.at += length;
        Ok((char, false))
    }

    /// The name in `[:name:]`, `[.name.]` or `[=name=]`.
    fn bracket_name(&mut self, kind: u8) -> Result<&[u8], CompileError> {
        let start = self.at + 2;
        let rest = &self.pattern[start..];
        // `[.].]` and `[...]` name the character after the opening.
        let skip = usize::from(kind != b':');
        let end = rest.iter().skip(skip).zip(rest.iter().skip(skip + 1)).position(|pair| pair == (&kind, &b']'));
        let end = end.ok_or(CompileError::Invalid("brackets ([ ]) not balanced"))? + skip;
        self.at = start + end + 2;
        Ok(&self.pattern[start..start + end])
    }
}

/// Whether the last two bytes are a backslash that is not itself escaped and an operator.
fn is_escaped_operator(text: &[u8]) -> bool {
    let end = text.len() - 1;
    text[..end].iter().rev().take_while(|&&byte| byte == b'\\').count() % 2 == 1
}

/// The first character of `text` and its length. The character is `None` for a byte that does
/// not start one.
pub(super) fn decode(text: &[u8], utf8: bool) -> Option<(Option<u32>, usize)> {
    let &first = text.first()?;
    if !utf8 || first < 0x80 {
        return Some((Some(u32::from(first)), 1));
    }
    let length = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Some((None, 1)),
    };
    let char = text.get(..length).and_then(|bytes| std::str::from_utf8(bytes).ok()?.chars().next());
    Some(char.map_or((None, 1), |char| (Some(u32::from(char)), length)))
}
