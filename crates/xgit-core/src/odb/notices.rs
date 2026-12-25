use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use crate::ctype;
use crate::Error;

/// One message for standard error that does not end the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// `error: `, upstream `error()` in library code.
    Error(Vec<u8>),
    /// `warning: `.
    Warning(Vec<u8>),
    /// No prefix.
    Plain(Vec<u8>),
    /// `hint: ` before every line, upstream `advise()`.
    Hint(Vec<u8>),
}

/// The messages that reading produced, in order. The library never prints, so a command
/// must call [`Notices::write_to`] before it writes its own error or ends. Clones share one
/// list.
#[derive(Clone, Debug, Default)]
pub struct Notices(Rc<RefCell<Vec<Notice>>>);

impl Notices {
    pub fn push(&self, notice: Notice) {
        self.0.borrow_mut().push(notice);
    }

    pub fn error(&self, message: impl Into<Vec<u8>>) {
        self.push(Notice::Error(message.into()));
    }

    pub fn warning(&self, message: impl Into<Vec<u8>>) {
        self.push(Notice::Warning(message.into()));
    }

    pub fn hint(&self, message: impl Into<Vec<u8>>) {
        self.push(Notice::Hint(message.into()));
    }

    /// Records a problem that has another way out, such as a second copy of an object.
    pub(crate) fn report(&self, problem: Error) {
        match problem {
            Error::Fatal(message)
            | Error::Failed { message, .. }
            | Error::Unsupported(message)
            | Error::Usage { text: message, .. } => self.error(message),
            Error::Status(_) | Error::ClosedOutput => {}
        }
    }

    /// Removes and returns everything recorded so far.
    pub fn take(&self) -> Vec<Notice> {
        self.0.take()
    }

    /// Writes and forgets everything recorded so far.
    pub fn write_to(&self, out: &mut dyn Write) -> io::Result<()> {
        for notice in self.take() {
            let (prefix, text) = match &notice {
                Notice::Error(text) => ("error: ", text),
                Notice::Warning(text) => ("warning: ", text),
                Notice::Plain(text) => ("", text),
                Notice::Hint(text) => {
                    for line in text.split(|&byte| byte == b'\n') {
                        out.write_all(if line.is_empty() { b"hint:" } else { b"hint: " })?;
                        out.write_all(line)?;
                        out.write_all(b"\n")?;
                    }
                    continue;
                }
            };
            out.write_all(prefix.as_bytes())?;
            let text = if prefix.is_empty() { text } else { &ctype::without_controls(text) };
            out.write_all(text)?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_print_once_and_in_order_across_clones() {
        let notices = Notices::default();
        notices.clone().error("one");
        notices.warning("two");
        notices.hint("three\n\nfour");
        let mut out = Vec::new();
        notices.write_to(&mut out).unwrap();
        notices.write_to(&mut out).unwrap();
        assert_eq!(out, b"error: one\nwarning: two\nhint: three\nhint:\nhint: four\n");
    }
}
