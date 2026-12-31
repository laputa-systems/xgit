use crate::config::Config;
use crate::error::message;
use crate::{Error, Result};

const MAX_PATH_LENGTH: usize = (i32::MAX / 2 - 1024) as usize;

/// Configuration that decides whether a file matches its entry and which paths may enter the
/// index.
#[derive(Clone, Debug)]
pub struct Settings {
    pub symlinks: bool,
    pub trust_executable: bool,
    pub trust_ctime: bool,
    pub check_stat: bool,
    pub use_nanosec: bool,
    /// `core.ignoreStat`: entries that come from a file are marked as assumed valid.
    pub assume_unchanged: bool,
    pub protect_hfs: bool,
    pub protect_ntfs: bool,
    pub max_path_length: usize,
}

impl Settings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let check_stat = match config.string("core.checkstat")? {
            Some(value) if value.eq_ignore_ascii_case(b"minimal") => false,
            Some(value) if !value.eq_ignore_ascii_case(b"default") => {
                let parts = [&"invalid value for 'core.checkstat': '" as _, &value as _, &"'" as _];
                return Err(Error::Fatal(message(parts)));
            }
            _ => true,
        };
        let max_path_length = match config.get("index.maxpathlen") {
            None => MAX_PATH_LENGTH,
            Some(entry) => {
                let maxlen = entry.size()?;
                if maxlen > i32::MAX as u64 {
                    return Err(Error::Failed {
                        message: message([
                            &format!("value for 'index.maxpathlen' exceeds maximum of {}", i32::MAX) as _,
                            &"\nfatal: " as _,
                            &entry.refusal() as _,
                        ]),
                        status: 128,
                    });
                }
                maxlen as usize
            }
        };
        let flag = |key: &str, default: bool| Ok::<_, Error>(config.flag(key)?.unwrap_or(default));
        Ok(Self {
            symlinks: flag("core.symlinks", true)?,
            trust_executable: flag("core.filemode", true)?,
            trust_ctime: flag("core.trustctime", true)?,
            check_stat,
            use_nanosec: flag("core.usenanosec", false)?,
            assume_unchanged: flag("core.ignorestat", false)?,
            protect_hfs: flag("core.protecthfs", cfg!(target_os = "macos"))?,
            protect_ntfs: flag("core.protectntfs", true)?,
            max_path_length,
        })
    }
}
