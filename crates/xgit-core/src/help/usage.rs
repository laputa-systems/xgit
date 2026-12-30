//! The help text `git <command> -h` and `git <command> --help-all` print for commands upstream
//! provides and xgit does not implement. Upstream answers from `parse_options`, `show_usage_if_asked`
//! or a plain `usage` before any work starts, so the text does not depend on the repository.
//! Generated from the pinned Git 2.98.0 build; see docs/provenance.tsv.

/// Which upstream help option a command line asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpKind {
    /// `-h`.
    Short,
    /// `--help-all`, which includes hidden options.
    All,
}

/// Where upstream writes an unimplemented command's help text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpOutput {
    /// Standard output, status 0.
    Stdout,
    /// Standard error, status 1.
    Stderr,
}

/// One help answer for an unimplemented command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnimplementedUsage {
    /// The complete text upstream prints.
    pub text: &'static [u8],
    /// The stream upstream writes the text to.
    pub output: HelpOutput,
}

/// The usage text of `git imap-send`; its early input check prints it on a malformed command line.
const IMAP_SEND_USAGE: &str = r#"usage: git imap-send [-v] [-q] [--[no-]curl] [--[no-]draft] [(--folder|-f) <folder>] < <mbox>
   or: git imap-send --list

    -v, --[no-]verbose    be more verbose
    -q, --[no-]quiet      be more quiet
    --[no-]curl           use libcurl to communicate with the IMAP server
    --[no-]draft          mark uploaded messages with the IMAP \Draft flag
    -f, --[no-]folder <folder>
                          specify the IMAP folder
    --[no-]list           list all folders on the IMAP server

"#;

/// The text `git <command> -h` or `--help-all` prints for an unimplemented command.
pub fn unimplemented_usage(command: &[u8], kind: HelpKind) -> Option<UnimplementedUsage> {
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
        b"difftool" if kind == HelpKind::All => r#"usage: git difftool [<options>] [<commit> [<commit>]] [--] [<path>...]

    -g, --[no-]gui        use `diff.guitool` instead of `diff.tool`
    -d, --[no-]dir-diff   perform a full-directory diff
    -y, --no-prompt       do not prompt before launching a diff tool
    --prompt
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
        b"imap-send" => IMAP_SEND_USAGE,
        b"mergetool" => r#"usage: git mergetool [--tool=tool] [--tool-help] [-y|--no-prompt|--prompt] [-g|--gui|--no-gui] [-O<orderfile>] [file to merge] ...
"#,
        b"quiltimport" => r#"usage: git quiltimport [options]

    -n, --[no-]dry-run    dry run
    --[no-]author ...     author name and email address for patches without any
    --[no-]patches ...    path to the quilt patches
    --[no-]series ...     path to the quilt series file
    --[no-]keep-non-patch Pass -b to git mailinfo

"#,
        b"request-pull" => r#"usage: git request-pull [options] start url [end]

    -p                    show patch text as well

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
        b"web--browse" => r#"usage: git web--browse [--browser=browser|--tool=browser] [--config=conf.var] url/file ...
"#,
        _ => return None,
    };
    let output = if kind == HelpKind::All && matches!(command, b"mergetool" | b"web--browse") {
        HelpOutput::Stderr
    } else {
        HelpOutput::Stdout
    };
    Some(UnimplementedUsage { text: text.as_bytes(), output })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unimplemented_command_answers_help_with_usage() {
        for name in [
            "bugreport", "credential-cache", "credential-cache--daemon", "diagnose", "difftool",
            "format-rev", "history", "imap-send", "interpret-trailers", "mergetool", "pack-redundant",
            "quiltimport", "remote-ext", "remote-fd", "replay", "request-pull", "verify-commit",
            "web--browse",
        ] {
            for kind in [HelpKind::Short, HelpKind::All] {
                let usage = unimplemented_usage(name.as_bytes(), kind).unwrap();
                let text = String::from_utf8(usage.text.to_vec()).unwrap();
                assert!(text.starts_with("usage: "), "{name}");
                assert!(text.ends_with('\n'), "{name}");
            }
        }
        assert!(unimplemented_usage(b"add", HelpKind::Short).is_none());
    }

    #[test]
    fn difftool_help_all_shows_the_hidden_prompt_option() {
        let short = unimplemented_usage(b"difftool", HelpKind::Short).unwrap();
        let all = unimplemented_usage(b"difftool", HelpKind::All).unwrap();
        assert!(!String::from_utf8(short.text.to_vec()).unwrap().contains("--prompt\n"));
        assert!(String::from_utf8(all.text.to_vec()).unwrap().contains("    --prompt\n"));
    }

    #[test]
    fn shell_helpers_print_help_all_on_standard_error() {
        for name in ["mergetool", "web--browse"] {
            let short = unimplemented_usage(name.as_bytes(), HelpKind::Short).unwrap();
            let all = unimplemented_usage(name.as_bytes(), HelpKind::All).unwrap();
            assert_eq!(short.output, HelpOutput::Stdout);
            assert_eq!(all.output, HelpOutput::Stderr);
        }
    }
}
