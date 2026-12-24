use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// How a command ends when it does not succeed. Each variant fixes the prefix, stream and
/// exit status that upstream Git uses, so call sites only supply the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// `fatal: <message>`, status 128. Upstream `die()`.
    Fatal(Vec<u8>),
    /// `error: <message>` with a command-specific status. Upstream `return error()`.
    Failed { message: Vec<u8>, status: u8 },
    /// Complete text, including `usage:`. A malformed command line prints it on standard error
    /// with status 129; `-h` sets `requested` and prints it on standard output with status 0.
    Usage { text: Vec<u8>, requested: bool },
    /// Behavior xgit does not have yet: `xgit: unsupported: <what>`, status 128.
    /// Raised before anything is written, never in place of a wrong answer.
    Unsupported(Vec<u8>),
    /// The status is the whole answer, as in `git merge-base --is-ancestor`.
    Status(u8),
    /// The reader of standard output went away: the process dies by SIGPIPE, silently.
    ClosedOutput,
}

impl Error {
    pub fn fatal(message: impl Into<Vec<u8>>) -> Self {
        Self::Fatal(message.into())
    }

    pub fn failed(message: impl Into<Vec<u8>>) -> Self {
        Self::Failed { message: message.into(), status: 1 }
    }

    pub fn unsupported(what: impl Into<Vec<u8>>) -> Self {
        Self::Unsupported(what.into())
    }

    /// Upstream `die_errno("<action> '<path>'")`.
    pub fn io(action: &str, path: &Path, error: &std::io::Error) -> Self {
        let mut message = format!("{action} '").into_bytes();
        message.extend_from_slice(path.as_os_str().as_bytes());
        message.extend_from_slice(format!("': {}", errno_text(error)).as_bytes());
        Self::Fatal(message)
    }

    pub fn status(&self) -> u8 {
        match self {
            Self::Fatal(_) | Self::Unsupported(_) => 128,
            Self::Usage { requested: true, .. } => 0,
            Self::Usage { requested: false, .. } => 129,
            Self::Failed { status, .. } | Self::Status(status) => *status,
            Self::ClosedOutput => 128 + 13,
        }
    }
}

/// `strerror` text: the standard library appends `(os error N)`, which Git does not print.
pub fn errno_text(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    }
}

/// Concatenates message fragments that may hold arbitrary path bytes.
pub fn message<'a>(parts: impl IntoIterator<Item = &'a dyn AsBytes>) -> Vec<u8> {
    parts.into_iter().flat_map(|part| part.as_message_bytes().iter().copied()).collect()
}

pub trait AsBytes {
    fn as_message_bytes(&self) -> &[u8];
}

impl AsBytes for &str {
    fn as_message_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsBytes for String {
    fn as_message_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsBytes for &[u8] {
    fn as_message_bytes(&self) -> &[u8] {
        self
    }
}

impl AsBytes for Vec<u8> {
    fn as_message_bytes(&self) -> &[u8] {
        self
    }
}

impl AsBytes for &OsStr {
    fn as_message_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsBytes for &Path {
    fn as_message_bytes(&self) -> &[u8] {
        self.as_os_str().as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_read_like_strerror() {
        let error = std::fs::read("/nonexistent/xgit").unwrap_err();
        let expected = b"could not open '/nonexistent/xgit': No such file or directory".to_vec();
        assert_eq!(Error::io("could not open", Path::new("/nonexistent/xgit"), &error), Error::Fatal(expected));
    }
}
