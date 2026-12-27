//! `git stage`: upstream's synonym for `git add`, with the same usage text.

use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    super::add::run(context, arguments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xgit_core::environment::Environment;
    use xgit_core::Error;

    #[test]
    fn help_names_add_as_upstream_does() {
        let mut out = Vec::new();
        let mut context = Context::new(Environment::default(), &mut out);
        let answer = run(&mut context, &[OsString::from("-h")]);
        let Some(Err(Error::Usage { text, requested: true })) = answer else {
            panic!("-h was not answered as requested usage");
        };
        assert!(text.starts_with(b"usage: git add [<options>] [--] <pathspec>...\n\n"));
    }
}
