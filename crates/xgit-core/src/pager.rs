//! The user's pager.

use std::os::unix::ffi::OsStrExt as _;

use crate::Result;
use crate::config::Config;
use crate::environment::Environment;

/// The shell command that pages output to a terminal, or `None` when paging is off.
/// Upstream `git_pager` with a terminal on standard output.
pub fn command(environment: &Environment, config: &Config) -> Result<Option<Vec<u8>>> {
    let variable = |name| environment.get(name).map(|value| value.as_bytes().to_vec());
    let configured = |config: &Config| match config.get("core.pager") {
        Some(entry) => entry.string().map(|value| Some(value.to_vec())),
        None => Ok(None),
    };
    let pager = match variable("GIT_PAGER") {
        Some(pager) => Some(pager),
        None => configured(config)?.or_else(|| variable("PAGER")),
    };
    let pager = pager.unwrap_or_else(|| b"less".to_vec());
    Ok(Some(pager).filter(|pager| !pager.is_empty() && pager != b"cat"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_pager_or_cat_turns_paging_off() {
        let mut environment = Environment::default();
        let pager = |environment: &Environment| command(environment, &Config::default()).unwrap();
        assert_eq!(pager(&environment), Some(b"less".to_vec()));
        environment.set("PAGER", "cat");
        assert_eq!(pager(&environment), None);
        environment.set("GIT_PAGER", "more");
        assert_eq!(pager(&environment), Some(b"more".to_vec()));
        environment.set("GIT_PAGER", "");
        assert_eq!(pager(&environment), None);
    }
}
