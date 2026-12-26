//! POSIX basic and extended regular expressions, as upstream takes them from the C library.
//!
//! Matches are leftmost-longest. Without back-references the time is at most proportional to
//! the size of the compiled pattern times the length of the text, whatever the pattern, and
//! the memory to the pattern alone. A pattern with back-references has no such algorithm: it
//! gets a fixed number of steps, and running out of them is an error, not a mismatch.
//!
//! Text and patterns are bytes. With [`Flags::utf8`], which stands for the character type of
//! the locale, `.` and bracket expressions take whole UTF-8 characters, and a byte that is not
//! part of one matches nothing. Classes and case then follow Unicode, which can differ from
//! the C library's tables outside ASCII.
//!
//! macOS and GNU `regcomp` do not accept the same language. Where one rejects a pattern, it is
//! invalid here: an empty expression or branch, a repetition after another one or after an
//! anchor, and a count above 255. Where they accept it with different meanings, compiling fails
//! with [`CompileError::Unsupported`]:
//!
//! - a backslash before a letter, a digit, `<`, `>`, `\`` or `'`, except back-references in
//!   basic expressions;
//! - `{,` in extended and `\{,` in basic expressions;
//! - in basic expressions `\+` or `\?` with nothing to repeat, and a branch that starts with
//!   `\|`;
//! - a repetition that allows zero times, of a group that can match just an anchor, as in
//!   `(^|,)?a`: macOS wants the anchor to match even for zero times;
//! - `[[:<:]]`, `[[:>:]]`, and collating symbols or equivalence classes that name more than one
//!   character.
//!
//! So do groups nested more than 250 deep and patterns that compile to more than 65,536 steps.
//! Ranges in brackets compare code points, not the collation order of the locale. Only the
//! whole match is reported, not what its groups matched.

mod matcher;
mod program;
mod syntax;

use std::ops::Range;

use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result};

/// Which language a pattern is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    Basic,
    Extended,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    /// `REG_ICASE`.
    pub ignore_case: bool,
    /// `REG_NEWLINE`: `^` and `$` also match around newlines, and `.` and negated brackets do
    /// not match one.
    pub newline: bool,
    /// The locale's characters are UTF-8, see [`uses_utf8`].
    pub utf8: bool,
}

/// Whether the environment selects a UTF-8 locale. Upstream `setlocale(LC_CTYPE, "")`.
pub fn uses_utf8(environment: &Environment) -> bool {
    let set = |name| environment.get(name).filter(|value| !value.is_empty());
    let Some(locale) = set("LC_ALL").or_else(|| set("LC_CTYPE")).or_else(|| set("LANG")) else { return false };
    let locale = locale.as_encoded_bytes();
    let charset = locale.iter().position(|&byte| byte == b'.').map_or(&b""[..], |dot| &locale[dot + 1..]);
    let charset = charset.split(|&byte| byte == b'@').next().unwrap_or_default();
    charset.eq_ignore_ascii_case(b"UTF-8") || charset.eq_ignore_ascii_case(b"UTF8")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompileError {
    /// Not a regular expression, with what `regerror` would say.
    Invalid(&'static str),
    /// Something the module documentation excludes.
    Unsupported(&'static str),
}

impl CompileError {
    /// The error of a command: `error: <before><pattern>` with `status` when upstream refuses the
    /// pattern too.
    pub fn into_failure(self, before: &str, pattern: &[u8], status: u8) -> Error {
        match self {
            Self::Invalid(_) => Error::Failed { message: message([&before as _, &pattern as _]), status },
            Self::Unsupported(what) => {
                Error::Unsupported(message([&what as _, &" in regular expression: " as _, &pattern as _]))
            }
        }
    }
}

/// Whether the text given to [`Regex::find`] starts a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStart {
    Yes,
    /// `REG_NOTBOL`: `^` does not match before the first character.
    No,
}

/// A compiled regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    program: program::Program,
    flags: Flags,
}

impl Regex {
    pub fn compile(pattern: &[u8], syntax: Syntax, flags: Flags) -> Result<Self, CompileError> {
        let tree = syntax::parse(pattern, syntax, flags)?;
        Ok(Self { program: program::compile(&tree)?, flags })
    }

    /// Whether the expression matches anywhere in `text`. Only a pattern with back-references
    /// can fail.
    pub fn is_match(&self, text: &[u8]) -> Result<bool> {
        let found = matcher::search(&self.program, self.flags, text, LineStart::Yes, matcher::Want::Any);
        found.map(|found| found.is_some())
    }

    /// The leftmost-longest match. Only a pattern with back-references can fail.
    pub fn find(&self, text: &[u8], line_start: LineStart) -> Result<Option<Range<usize>>> {
        matcher::search(&self.program, self.flags, text, line_start, matcher::Want::Longest)
    }

    /// The leftmost-longest match and what each group matched. The first entry is the whole
    /// match; groups that took no part are `None`. Only a pattern with back-references can fail.
    pub fn find_captures(
        &self,
        text: &[u8],
        line_start: LineStart,
    ) -> Result<Option<Vec<Option<Range<usize>>>>> {
        let Some(found) = matcher::search_captures(&self.program, self.flags, text, line_start)?
        else {
            return Ok(None);
        };
        let mut groups = vec![Some(found.range)];
        let mut slot = 0usize;
        while slot + 1 < found.slots.len() {
            groups.push(match (found.slots[slot], found.slots[slot + 1]) {
                (Some(begin), Some(end)) => Some(begin..end),
                _ => None,
            });
            slot += 2;
        }
        Ok(Some(groups))
    }
}

#[cfg(test)]
mod tests;
