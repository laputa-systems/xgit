//! The usage text `git <command> -h` prints for the builtins upstream compiles and xgit does not
//! implement. Upstream answers from `parse_options`, `show_usage_if_asked` or a plain `usage`
//! before any work starts, so the text does not depend on the repository. Generated from the
//! pinned Git 2.98.0 build; see docs/provenance.tsv.

/// The full text of `git <command> -h` for an unimplemented builtin, on standard output and
/// with exit status 0.
pub fn unimplemented_usage(command: &[u8]) -> Option<&'static [u8]> {
    let text: &'static str = match command {
        b"bugreport" => r#"usage: git bugreport [(-o | --output-directory) <path>]
                     [(-s | --suffix) <format> | --no-suffix]
                     [--diagnose[=<mode>]]

    --[no-]diagnose[=<mode>]
                          create an additional zip archive of detailed diagnostics (default 'stats')
    -o, --[no-]output-directory <path>
                          specify a destination for the bugreport file(s)
    -s, --[no-]suffix <format>
                          specify a strftime format suffix for the filename(s)

"#,
        b"credential-cache" => r#"usage: git credential-cache [<options>] <action>

    --[no-]timeout <n>    number of seconds to cache credentials
    --[no-]socket <path>  path of cache-daemon socket

"#,
        b"credential-cache--daemon" => r#"usage: git credential-cache--daemon [--debug] <socket-path>

    --[no-]debug          print debugging messages to stderr

"#,
        b"diagnose" => r#"usage: git diagnose [(-o | --output-directory) <path>] [(-s | --suffix) <format>]
                    [--mode=<mode>]

    -o, --[no-]output-directory <path>
                          specify a destination for the diagnostics archive
    -s, --[no-]suffix <format>
                          specify a strftime format suffix for the filename
    --mode (stats|all)    specify the content of the diagnostic archive

"#,
        b"difftool" => r#"usage: git difftool [<options>] [<commit> [<commit>]] [--] [<path>...]

    -g, --[no-]gui        use `diff.guitool` instead of `diff.tool`
    -d, --[no-]dir-diff   perform a full-directory diff
    -y, --no-prompt       do not prompt before launching a diff tool
    --[no-]symlinks       use symlinks in dir-diff mode
    -t, --[no-]tool <tool>
                          use the specified diff tool
    --[no-]tool-help      print a list of diff tools that may be used with `--tool`
    --[no-]trust-exit-code
                          make 'git-difftool' exit when an invoked diff tool returns a non-zero exit code
    -x, --[no-]extcmd <command>
                          specify a custom command for viewing diffs
    --no-index            passed to `diff`
    --index               opposite of --no-index

"#,
        b"format-rev" => r#"usage: (EXPERIMENTAL!) git format-rev --stdin-mode=<mode> --format=<pretty> [--[no-]notes=<ref>] [-z] [--[no-]null-output] [--[no-]null-input]

    --[no-]format <format>
                          pretty format to use
    --[no-]stdin-mode <stdin-mode>
                          how revs are processed
    --[no-]notes <notes>  display notes for pretty format
    -z, --null            Use NUL for input and output termination
    --[no-]null-input     Use NUL for input termination
    --[no-]null-output    Use NUL for output termination

"#,
        b"history" => r#"usage: git history drop <commit> [--dry-run] [--update-refs=(branches|head)] [--empty=(drop|keep|abort)] [--[no-]gpg-sign[=<key-id>]]
   or: git history fixup <commit> [--dry-run] [--update-refs=(branches|head)] [--reedit-message] [--empty=(drop|keep|abort)] [--[no-]gpg-sign[=<key-id>]]
   or: git history reword <commit> [--dry-run] [--update-refs=(branches|head)] [--[no-]gpg-sign[=<key-id>]]
   or: git history split <commit> [--dry-run] [--update-refs=(branches|head)] [--[no-]gpg-sign[=<key-id>]] [--] [<pathspec>...]
   or: git history squash [--dry-run] [--update-refs=(branches|head)] [--[no-]edit] [--[no-]gpg-sign[=<key-id>]] <revision-range>

"#,
        b"interpret-trailers" => r#"usage: git interpret-trailers [--in-place] [--trim-empty]
                              [(--trailer (<key>|<key-alias>)[(=|:)<value>])...]
                              [--parse] [<file>...]

    --[no-]in-place       edit files in place
    --[no-]trim-empty     trim empty trailers
    --[no-]where <placement>
                          where to place the new trailer
    --[no-]if-exists <action>
                          action if trailer already exists
    --[no-]if-missing <action>
                          action if trailer is missing
    --[no-]only-trailers  output only the trailers
    --[no-]only-input     do not apply trailer.<key-alias> configuration variables
    --[no-]unfold         reformat multiline trailer values as single-line values
    --parse               alias for --only-trailers --only-input --unfold
    --no-divider          do not treat "---" as the end of input
    --divider             opposite of --no-divider
    --[no-]trailer <trailer>
                          trailer(s) to add

"#,
        b"pack-redundant" => r#"usage: git pack-redundant [--verbose] [--alt-odb] (--all | <pack-filename>...)
"#,
        b"remote-ext" => r#"usage: git remote-ext <remote> <url>
"#,
        b"remote-fd" => r#"usage: git remote-fd <remote> <url>
"#,
        b"replay" => r#"usage: (EXPERIMENTAL!) git replay ([--contained] --onto=<newbase> | --advance=<branch> | --revert=<branch>)
       [--ref=<ref>] [--ref-action=<mode>] [--linearize] <revision-range>

    --[no-]contained      update all branches that point at commits in <revision-range>
    --onto <revision>     replay onto given commit
    --advance <branch>    make replay advance given branch
    --revert <branch>     revert commits onto given branch
    --ref <branch>        reference to update with result
    --ref-action <mode>   control ref update behavior (update|print)
    --[no-]linearize      drop merge commits, replaying only non-merge commits

"#,
        b"verify-commit" => r#"usage: git verify-commit [-v | --verbose] [--raw] <commit>...

    -v, --[no-]verbose    print commit contents
    --[no-]raw            print raw gpg status output

"#,
        _ => return None,
    };
    Some(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unimplemented_builtin_answers_help_with_usage() {
        for name in [
            "bugreport", "credential-cache", "credential-cache--daemon", "diagnose", "difftool",
            "format-rev", "history", "interpret-trailers", "pack-redundant", "remote-ext", "remote-fd", "replay", "verify-commit",
        ] {
            let text = String::from_utf8(unimplemented_usage(name.as_bytes()).unwrap().to_vec()).unwrap();
            assert!(text.starts_with("usage: "), "{name}");
            assert!(text.ends_with('\n'), "{name}");
        }
        assert!(unimplemented_usage(b"add").is_none());
    }
}
