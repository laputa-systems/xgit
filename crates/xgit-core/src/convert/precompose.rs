//! On macOS, the spelling of a name in UTF-8 as the repository keeps it, from the decomposed
//! spelling that the file system may use. Upstream `compat/precompose_utf8.c`.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::system::Iconv;
use crate::Result;

/// Converts decomposed names into their precomposed form while `core.precomposeunicode` is on.
///
/// Only macOS builds precompose, as upstream does with `PRECOMPOSE_UNICODE`.
#[derive(Debug)]
pub struct Precompose {
    enabled: bool,
    converter: RefCell<Option<Option<Iconv>>>,
}

impl Precompose {
    pub fn from_config(config: &Config) -> Result<Self> {
        let enabled = cfg!(target_os = "macos") && config.flag("core.precomposeunicode")?.unwrap_or(false);
        Ok(Self { enabled, converter: RefCell::new(None) })
    }

    /// Whether conversion can happen at all.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The precomposed bytes, or `None` when they are the input itself.
    pub fn maybe(&self, input: &[u8]) -> Option<Vec<u8>> {
        if !self.enabled || !input.iter().any(|byte| byte & 0x80 != 0) {
            return None;
        }
        let mut slot = self.converter.borrow_mut();
        let converter = slot.get_or_insert_with(|| Iconv::open(b"UTF-8-MAC", b"UTF-8"));
        let output = converter.as_mut()?.convert(input)?;
        (output != input).then_some(output)
    }

    /// The precomposed bytes, unchanged when conversion does not apply or fails.
    pub fn bytes(&self, input: &[u8]) -> Vec<u8> {
        self.maybe(input).unwrap_or_else(|| input.to_vec())
    }

    pub fn os_str(&self, input: &OsStr) -> OsString {
        self.maybe(input.as_bytes()).map_or_else(|| input.to_os_string(), OsString::from_vec)
    }

    pub fn path(&self, input: &Path) -> PathBuf {
        PathBuf::from(self.os_str(input.as_os_str()))
    }

    /// Precomposed command-line arguments. Upstream `precompose_argv_prefix`.
    pub fn arguments(&self, arguments: &[OsString]) -> Vec<OsString> {
        if !self.enabled {
            return arguments.to_vec();
        }
        arguments.iter().map(|argument| self.os_str(argument)).collect()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn converting() -> Precompose {
        Precompose { enabled: true, converter: RefCell::new(None) }
    }

    #[test]
    fn decomposed_names_are_precomposed() {
        let precompose = converting();
        assert_eq!(precompose.bytes("A\u{308}".as_bytes()), "\u{c4}".as_bytes());
        assert_eq!(precompose.bytes("O\u{308}".as_bytes()), "\u{d6}".as_bytes());
        assert_eq!(precompose.bytes("e\u{301}".as_bytes()), "\u{e9}".as_bytes());
    }

    #[test]
    fn composed_or_non_ascii_clear_names_stay_as_they_are() {
        let precompose = converting();
        assert_eq!(precompose.maybe("\u{c4}".as_bytes()), None);
        assert_eq!(precompose.maybe(b"plain/path/"), None);
        assert_eq!(precompose.maybe(b"\xff"), None);
    }

    #[test]
    fn disabled_conversion_keeps_every_name() {
        let precompose = Precompose { enabled: false, converter: RefCell::new(None) };
        assert_eq!(precompose.maybe("A\u{308}".as_bytes()), None);
    }
}
