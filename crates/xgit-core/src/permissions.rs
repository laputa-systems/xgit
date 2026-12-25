use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::config::{Config, parse_bool};
use crate::{Error, Result};

const SET_GID: u32 = 0o2000;

/// `core.sharedRepository`: how files Git creates deviate from the umask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sharing {
    Umask,
    /// Permission bits added to what the umask left.
    Widen(u32),
    /// Permission bits that replace it.
    Exact(u32),
}

impl Sharing {
    pub fn from_config(config: &Config) -> Result<Self> {
        let Some(entry) = config.get("core.sharedrepository") else { return Ok(Self::Umask) };
        let Some(value) = &entry.value else { return Ok(Self::Widen(0o660)) };
        Self::parse(value)
    }

    /// Upstream `git_config_perm`.
    pub fn parse(value: &[u8]) -> Result<Self> {
        match value {
            b"umask" => return Ok(Self::Umask),
            b"group" => return Ok(Self::Widen(0o660)),
            b"all" | b"world" | b"everybody" => return Ok(Self::Widen(0o664)),
            _ => {}
        }
        let octal = std::str::from_utf8(value).ok().and_then(|text| u32::from_str_radix(text, 8).ok());
        match octal {
            Some(0) => Ok(Self::Umask),
            Some(1) => Ok(Self::Widen(0o660)),
            Some(2) => Ok(Self::Widen(0o664)),
            Some(mode) if mode & 0o600 == 0o600 => Ok(Self::Exact(mode & 0o666)),
            Some(mode) => Err(Error::fatal(format!(
                "problem with core.sharedRepository filemode value (0{mode:03o}).\n\
                 The owner of files must always have read and write permissions."
            ))),
            None => match parse_bool(value) {
                Some(true) => Ok(Self::Widen(0o660)),
                Some(false) => Ok(Self::Umask),
                None => Err(Error::fatal(format!(
                    "bad boolean config value '{}' for 'core.sharedrepository'",
                    String::from_utf8_lossy(value)
                ))),
            },
        }
    }

    /// Applies the setting to a file or directory just created. Upstream
    /// `adjust_shared_perm`.
    pub fn apply(self, path: &Path) -> io::Result<()> {
        if self == Self::Umask {
            return Ok(());
        }
        let metadata = fs::symlink_metadata(path)?;
        let old = metadata.permissions().mode() & 0o7777;
        let new = self.adjusted(old, metadata.is_dir());
        if new != old {
            fs::set_permissions(path, fs::Permissions::from_mode(new))?;
        }
        Ok(())
    }

    fn adjusted(self, mode: u32, directory: bool) -> u32 {
        let mut tweak = match self {
            Self::Umask => return mode,
            Self::Widen(bits) | Self::Exact(bits) => bits,
        };
        if mode & 0o200 == 0 {
            tweak &= !0o222;
        }
        if mode & 0o100 != 0 {
            tweak |= (tweak & 0o444) >> 2;
        }
        let shared = match self {
            Self::Exact(_) => (mode & !0o777) | tweak,
            _ => mode | tweak,
        };
        if !directory {
            return shared;
        }
        let shared = shared | ((shared & 0o444) >> 2);
        if shared & 0o060 != 0 { shared | SET_GID } else { shared }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_parse_like_git_config_perm() {
        let parse = |value: &str| Sharing::parse(value.as_bytes());
        assert_eq!(parse("true").unwrap(), Sharing::Widen(0o660));
        assert_eq!(parse("2").unwrap(), Sharing::Widen(0o664));
        assert_eq!(parse("0640").unwrap(), Sharing::Exact(0o640));
        assert_eq!(parse("false").unwrap(), Sharing::Umask);
        assert!(parse("0400").is_err());
        assert!(parse("sometimes").is_err());
    }

    #[test]
    fn read_only_files_never_gain_write_bits() {
        assert_eq!(Sharing::Widen(0o660).adjusted(0o444, false), 0o444);
        assert_eq!(Sharing::Widen(0o660).adjusted(0o644, false), 0o664);
        assert_eq!(Sharing::Exact(0o640).adjusted(0o644, false), 0o640);
        assert_eq!(Sharing::Widen(0o660).adjusted(0o755, true), 0o2775);
        assert_eq!(Sharing::Exact(0o600).adjusted(0o755, true), 0o700);
    }
}
