//! Names for new files that no other file has.
//!
//! Ported from `git_mkstemps_mode` in upstream `wrapper.c`.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;

const LETTERS: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const ATTEMPTS: usize = 16384;

/// Six letters and digits that take the place of `XXXXXX`.
pub fn random_suffix() -> String {
    let mut value = RandomState::new().build_hasher().finish();
    let mut suffix = String::new();
    for _ in 0..6 {
        suffix.push(char::from(LETTERS[(value % 62) as usize]));
        value /= 62;
    }
    suffix
}

/// Creates a private file named `prefix` and a random suffix, and returns the name. The file is
/// a result of the command, so unlike those of [`crate::interrupt`] it outlives a signal.
pub fn create(prefix: &[u8]) -> io::Result<(Vec<u8>, File)> {
    let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
    for _ in 0..ATTEMPTS {
        let name = [prefix, random_suffix().as_bytes()].concat();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        match options.open(OsStr::from_bytes(&name)) {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_are_six_letters_or_digits_and_differ() {
        let (first, second) = (random_suffix(), random_suffix());
        assert_eq!(first.len(), 6);
        assert!(first.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_ne!(first, second);
    }
}
