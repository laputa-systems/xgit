//! The shell merge strategies, ported from upstream Git `git-merge-one-file.sh` and
//! `git-sh-setup.sh`.
//!
//! Each entry point runs in the top of the worktree, as the script does after `cd_to_toplevel`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::Result;

/// What a strategy script needs from the command that runs it: the `git` commands it invokes
/// and the lines it prints.
pub trait Shell {
    /// Runs `git <command> <arguments...>` and returns its exit status.
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8>;
    /// Runs `$(git <command> <arguments...>)` and returns its standard output.
    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>>;
    /// `echo` to standard output.
    fn echo(&mut self, line: &[u8]) -> Result<()>;
    /// A line written to standard error by the script.
    fn error(&mut self, line: &[u8]) -> Result<()>;
}

const USAGE: &[u8] = b"usage: git merge-one-file <orig blob> <our blob> <their blob> <path> <orig mode> <our mode> <their mode>";

/// The `LONG_USAGE` of `git-merge-one-file.sh`, after `git-sh-setup.sh` prepends its own usage
/// line and exits for `-h`. Returned without the final newline that `echo` adds.
pub fn one_file_usage() -> Vec<u8> {
    [
        USAGE,
        b"",
        USAGE,
        b"",
        b"Blob ids and modes should be empty for missing files.",
    ]
    .join(&b'\n')
}

/// `git merge-one-file`, as upstream's `git-merge-one-file.sh` adds to what `git-sh-setup.sh`
/// does before it: handle `-h`, require a worktree and then act on the seven arguments.
pub fn one_file(arguments: &[&[u8]], shell: &mut impl Shell) -> Result<u8> {
    let Ok(words) = <&[&[u8]; 7]>::try_from(arguments) else {
        shell.echo(&one_file_usage())?;
        return Ok(1);
    };
    let [base, ours, theirs, path, base_mode, our_mode, their_mode] = *words;

    match classify(base, ours, theirs) {
        Case::Delete => {
            if (our_mode.is_empty() && base_mode != their_mode)
                || (their_mode.is_empty() && base_mode != our_mode)
            {
                shell.error(&join(&[b"ERROR: File ", path, b" deleted on one branch but had its"]))?;
                shell.error(b"ERROR: permissions changed on the other.")?;
                return Ok(1);
            }
            if !ours.is_empty() {
                shell.echo(&join(&[b"Removing ", path]))?;
            } else {
                return shell.git("update-index", &[b"--remove", b"--", path]);
            }
            if is_regular_file(path)
                && std::fs::remove_file(as_path(path)).is_ok()
                && let Some(at) = path.iter().rposition(|&byte| byte == b'/')
            {
                remove_empty_directories(&path[..at]);
            }
            shell.git("update-index", &[b"--remove", b"--", path])
        }
        Case::AddedOurs => {
            shell.git("update-index", &[b"--add", b"--cacheinfo", our_mode, ours, path])
        }
        Case::AddedTheirs => {
            shell.echo(&join(&[b"Adding ", path]))?;
            if is_regular_file(path) {
                shell.error(&join(&[b"ERROR: untracked ", path, b" is overwritten by the merge."]))?;
                return Ok(1);
            }
            if shell.git("update-index", &[b"--add", b"--cacheinfo", their_mode, theirs, path])? != 0 {
                return Ok(1);
            }
            shell.git("checkout-index", &[b"-u", b"-f", b"--", path])
        }
        Case::AddedBoth => {
            if our_mode != their_mode {
                shell.error(&join(&[b"ERROR: File ", path, b" added identically in both branches,"]))?;
                shell.error(&join(&[
                    b"ERROR: but permissions conflict ",
                    our_mode,
                    b"->",
                    their_mode,
                    b".",
                ]))?;
                return Ok(1);
            }
            shell.echo(&join(&[b"Adding ", path]))?;
            if shell.git("update-index", &[b"--add", b"--cacheinfo", our_mode, ours, path])? != 0 {
                return Ok(1);
            }
            shell.git("checkout-index", &[b"-u", b"-f", b"--", path])
        }
        Case::ModifiedBoth => {
            if our_mode == b"120000" || their_mode == b"120000" {
                shell.error(&join(&[b"ERROR: ", path, b": Not merging symbolic link changes."]))?;
                return Ok(1);
            }
            if our_mode == b"160000" || their_mode == b"160000" {
                shell.error(&join(&[b"ERROR: ", path, b": Not merging conflicting submodule changes."]))?;
                return Ok(1);
            }

            let src1 = trimmed(shell.capture("unpack-file", &[ours])?);
            let src2 = trimmed(shell.capture("unpack-file", &[theirs])?);
            let orig = if base.is_empty() {
                shell.echo(&join(&[b"Added ", path, b" in both, but differently."]))?;
                let empty = trimmed(shell.capture("hash-object", &[b"/dev/null"])?);
                trimmed(shell.capture("unpack-file", &[empty.as_slice()])?)
            } else {
                shell.echo(&join(&[b"Auto-merging ", path]))?;
                trimmed(shell.capture("unpack-file", &[base])?)
            };

            let mut ret = shell.git("merge-file", &[&src1, &orig, &src2])?;
            let mut message: Vec<u8> = Vec::new();
            if ret != 0 || base.is_empty() {
                message = b"content conflict".to_vec();
                ret = 1;
            }

            if shell.git("checkout-index", &[b"-f", b"--stage=2", b"--", path])? != 0 {
                return Ok(1);
            }
            if std::fs::read(as_path(&src1))
                .and_then(|data| std::fs::write(as_path(path), data))
                .is_err()
            {
                return Ok(1);
            }
            for file in [&orig, &src1, &src2] {
                let _ = std::fs::remove_file(as_path(file));
            }

            if our_mode != their_mode {
                if !message.is_empty() {
                    message.extend_from_slice(b", ");
                }
                message.extend_from_slice(b"permissions conflict: ");
                message.extend_from_slice(base_mode);
                message.extend_from_slice(b"->");
                message.extend_from_slice(our_mode);
                message.push(b',');
                message.extend_from_slice(their_mode);
                ret = 1;
            }

            if ret != 0 {
                shell.error(&join(&[b"ERROR: ", message.as_slice(), b" in ", path]))?;
                return Ok(1);
            }
            shell.git("update-index", &[b"--", path])
        }
        Case::Unknown => {
            shell.error(&join(&[
                b"ERROR: ",
                path,
                b": Not handling case ",
                base,
                b" -> ",
                ours,
                b" -> ",
                theirs,
            ]))?;
            Ok(1)
        }
    }
}

/// The output of `git merge-resolve -h`: `git-sh-setup` expands an unset `USAGE` after a space.
pub fn resolve_usage() -> &'static [u8] {
    b"usage: git merge-resolve "
}

/// `git merge-resolve`, as upstream's `git-merge-resolve.sh` adds to what `git-sh-setup.sh`
/// does before it: resolve two heads using up to all of their merge bases.
pub fn resolve(arguments: &[&[u8]], shell: &mut impl Shell) -> Result<u8> {
    if shell.git("diff-index", &[b"--quiet", b"--cached", b"HEAD", b"--"])? != 0 {
        shell.echo(b"Error: Your local changes to the following files would be overwritten by merge")?;
        if let Ok(output) = shell.capture("diff-index", &[b"--cached", b"--name-only", b"HEAD", b"--"]) {
            for line in complete_lines(&output) {
                shell.echo(&join(&[b"    ", line]))?;
            }
        }
        return Ok(2);
    }

    let (bases, head, remotes) = strategy_arguments(arguments);
    if two_or_more_remotes(&remotes) {
        return Ok(2);
    }
    if bases.is_empty() {
        return Ok(2);
    }

    let _ = shell.git("update-index", &[b"-q", b"--refresh"])?;
    let mut read_tree = vec![b"-u".to_vec(), b"-m".to_vec(), b"--aggressive".to_vec()];
    read_tree.extend(field_split(&join(&[
        bases.as_slice(),
        b" ",
        head.as_slice(),
        b" ",
        remotes.as_slice(),
    ])));
    let words: Vec<&[u8]> = read_tree.iter().map(Vec::as_slice).collect();
    if shell.git("read-tree", &words)? != 0 {
        return Ok(2);
    }

    shell.echo(b"Trying simple merge.")?;
    if shell.capture("write-tree", &[]).is_ok() {
        return Ok(0);
    }
    shell.echo(b"Simple merge failed, trying Automatic merge.")?;
    let status = shell.git("merge-index", &[b"-o", b"git-merge-one-file", b"-a"])?;
    Ok(if status == 0 { 0 } else { 1 })
}

fn complete_lines(output: &[u8]) -> Vec<&[u8]> {
    if output.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&[u8]> = output.split(|&byte| byte == b'\n').collect();
    if output.last() == Some(&b'\n') {
        lines.pop();
    }
    lines
}

fn strategy_arguments(arguments: &[&[u8]]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (mut bases, mut head, mut remotes) = (Vec::new(), Vec::new(), Vec::new());
    let mut seen_separator: &[u8] = b"";
    for &argument in arguments {
        let subject = join(&[
            b",",
            seen_separator,
            b",",
            head.as_slice(),
            b",",
            argument,
            b",",
        ]);
        if subject.ends_with(b",--,") {
            seen_separator = b"yes";
        } else if seen_separator == b"yes" && head.is_empty() {
            head.extend_from_slice(argument);
        } else if seen_separator == b"yes" {
            remotes.extend_from_slice(argument);
            remotes.push(b' ');
        } else {
            bases.extend_from_slice(argument);
            bases.push(b' ');
        }
    }
    (bases, head, remotes)
}

fn two_or_more_remotes(remotes: &[u8]) -> bool {
    remotes.len() >= 3 && remotes[1..remotes.len() - 1].contains(&b' ')
}

fn field_split(text: &[u8]) -> Vec<Vec<u8>> {
    text.split(|&byte| matches!(byte, b' ' | b'\t' | b'\n'))
        .filter(|field| !field.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Delete,
    AddedOurs,
    AddedTheirs,
    AddedBoth,
    ModifiedBoth,
    Unknown,
}

fn classify(base: &[u8], ours: &[u8], theirs: &[u8]) -> Case {
    let subject = subject(base, ours, theirs);
    let is = |parts: &[&[u8]]| subject == join(parts);
    if is(&[base, b".."]) || is(&[base, b".", base]) || is(&[base, base, b"."]) {
        Case::Delete
    } else if is(&[b".", ours, b"."]) {
        Case::AddedOurs
    } else if is(&[b"..", theirs]) {
        Case::AddedTheirs
    } else if is(&[b".", theirs, ours]) {
        Case::AddedBoth
    } else if is(&[base, ours, theirs]) || is(&[b".", ours, theirs]) {
        Case::ModifiedBoth
    } else {
        Case::Unknown
    }
}

fn subject<'a>(base: &'a [u8], ours: &'a [u8], theirs: &'a [u8]) -> Vec<u8> {
    let slot = |value: &'a [u8]| -> &'a [u8] {
        if value.is_empty() { b"." } else { value }
    };
    join(&[slot(base), slot(ours), slot(theirs)])
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn trimmed(mut output: Vec<u8>) -> Vec<u8> {
    while output.last() == Some(&b'\n') {
        output.pop();
    }
    output
}

fn as_path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn is_regular_file(path: &[u8]) -> bool {
    std::fs::metadata(as_path(path)).is_ok_and(|meta| meta.is_file())
}

fn remove_empty_directories(mut directory: &[u8]) {
    while !directory.is_empty() && std::fs::remove_dir(as_path(directory)).is_ok() {
        match directory.iter().rposition(|&byte| byte == b'/') {
            Some(at) => directory = &directory[..at],
            None => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    struct Recorder {
        commands: Vec<(String, Vec<Vec<u8>>)>,
        out: Vec<Vec<u8>>,
        err: Vec<Vec<u8>>,
        status: u8,
    }

    impl Recorder {
        fn new() -> Self {
            Self { commands: Vec::new(), out: Vec::new(), err: Vec::new(), status: 0 }
        }
    }

    impl Shell for Recorder {
        fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
            self.commands.push((command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect()));
            Ok(self.status)
        }

        fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
            self.commands.push((command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect()));
            Ok(b".merge_file_abc123\n".to_vec())
        }

        fn echo(&mut self, line: &[u8]) -> Result<()> {
            self.out.push(line.to_vec());
            Ok(())
        }

        fn error(&mut self, line: &[u8]) -> Result<()> {
            self.err.push(line.to_vec());
            Ok(())
        }
    }

    #[test]
    fn usage_matches_git_sh_setup_long_usage() {
        let text = String::from_utf8(one_file_usage()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], String::from_utf8_lossy(USAGE));
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], lines[0]);
        assert_eq!(lines[4], "Blob ids and modes should be empty for missing files.");
    }

    #[test]
    fn short_usage_prints_long_usage_and_fails() {
        let mut shell = Recorder::new();
        assert_eq!(one_file(&[b"x"], &mut shell).unwrap(), 1);
        assert_eq!(shell.out.len(), 1);
        assert!(String::from_utf8_lossy(&shell.out[0]).starts_with("usage: git merge-one-file "));
    }

    #[test]
    fn delete_case_removes_from_index_and_reports_permission_conflict() {
        let mut shell = Recorder::new();
        let words: [&[u8]; 7] = [b"aaa", b"", b"", b"f", b"100644", b"", b"100644"];
        assert_eq!(one_file(&words, &mut shell).unwrap(), 0);
        assert_eq!(
            shell.commands,
            vec![("update-index".to_owned(), vec![b"--remove".to_vec(), b"--".to_vec(), b"f".to_vec()])]
        );

        let mut shell = Recorder::new();
        let words: [&[u8]; 7] = [b"aaa", b"", b"", b"f", b"100644", b"", b"100755"];
        assert_eq!(one_file(&words, &mut shell).unwrap(), 1);
        assert_eq!(shell.err[0], b"ERROR: File f deleted on one branch but had its".to_vec());
    }

    #[test]
    fn added_in_one_and_both_cases_choose_their_commands() {
        let mut shell = Recorder::new();
        let words: [&[u8]; 7] = [b"", b"bbb", b"", b"f", b"", b"100644", b""];
        assert_eq!(one_file(&words, &mut shell).unwrap(), 0);
        assert_eq!(
            shell.commands,
            vec![(
                "update-index".to_owned(),
                vec![
                    b"--add".to_vec(),
                    b"--cacheinfo".to_vec(),
                    b"100644".to_vec(),
                    b"bbb".to_vec(),
                    b"f".to_vec()
                ]
            )]
        );

        let mut shell = Recorder::new();
        let words: [&[u8]; 7] = [b"", b"bbb", b"bbb", b"f", b"", b"100644", b"100755"];
        assert_eq!(one_file(&words, &mut shell).unwrap(), 1);
        assert_eq!(
            shell.err,
            vec![
                b"ERROR: File f added identically in both branches,".to_vec(),
                b"ERROR: but permissions conflict 100644->100755.".to_vec(),
            ]
        );
    }

    #[test]
    fn classification_follows_the_shell_case_patterns() {
        assert_eq!(classify(b"a", b"b", b"c"), Case::ModifiedBoth);
        assert_eq!(classify(b"", b"b", b"c"), Case::ModifiedBoth);
        assert_eq!(classify(b"a", b"", b""), Case::Delete);
        assert_eq!(classify(b"a", b"", b"a"), Case::Delete);
        assert_eq!(classify(b"a", b"a", b""), Case::Delete);
        assert_eq!(classify(b"", b"b", b""), Case::AddedOurs);
        assert_eq!(classify(b"", b"", b"c"), Case::AddedTheirs);
        assert_eq!(classify(b"", b"b", b"b"), Case::AddedBoth);
        assert_eq!(classify(b"a", b"", b"c"), Case::Unknown);
    }

    struct ResolveRecorder {
        statuses: std::collections::VecDeque<u8>,
        captures: std::collections::VecDeque<Result<Vec<u8>>>,
        calls: Vec<(String, Vec<Vec<u8>>)>,
        out: Vec<Vec<u8>>,
        err: Vec<Vec<u8>>,
    }

    impl ResolveRecorder {
        fn new(statuses: &[u8], captures: Vec<Result<Vec<u8>>>) -> Self {
            Self {
                statuses: statuses.iter().copied().collect(),
                captures: captures.into(),
                calls: Vec::new(),
                out: Vec::new(),
                err: Vec::new(),
            }
        }
    }

    impl Shell for ResolveRecorder {
        fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
            self.calls.push((command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect()));
            Ok(self.statuses.pop_front().unwrap_or(0))
        }

        fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
            self.calls.push((command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect()));
            self.captures.pop_front().unwrap_or_else(|| Ok(Vec::new()))
        }

        fn echo(&mut self, line: &[u8]) -> Result<()> {
            self.out.push(line.to_vec());
            Ok(())
        }

        fn error(&mut self, line: &[u8]) -> Result<()> {
            self.err.push(line.to_vec());
            Ok(())
        }
    }

    fn call(command: &str, arguments: &[&[u8]]) -> (String, Vec<Vec<u8>>) {
        (command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect())
    }

    #[test]
    fn resolve_reports_local_changes_before_parsing() {
        let mut shell = ResolveRecorder::new(&[1], vec![Ok(b"b\nc".to_vec())]);
        let arguments: [&[u8]; 5] = [b"base", b"--", b"head", b"r1", b"r2"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 2);
        assert_eq!(
            shell.calls,
            vec![
                call("diff-index", &[b"--quiet", b"--cached", b"HEAD", b"--"]),
                call("diff-index", &[b"--cached", b"--name-only", b"HEAD", b"--"]),
            ]
        );
        assert_eq!(
            shell.out,
            vec![
                b"Error: Your local changes to the following files would be overwritten by merge"
                    .to_vec(),
                b"    b".to_vec(),
                b"    c".to_vec(),
            ]
        );
    }

    #[test]
    fn resolve_refuses_more_than_one_remote_or_no_base() {
        let mut shell = ResolveRecorder::new(&[0], vec![]);
        let arguments: [&[u8]; 5] = [b"base", b"--", b"head", b"one", b"two"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 2);
        assert_eq!(
            shell.calls,
            vec![call("diff-index", &[b"--quiet", b"--cached", b"HEAD", b"--"])]
        );

        let mut shell = ResolveRecorder::new(&[0], vec![]);
        let arguments: [&[u8]; 3] = [b"--", b"head", b"remote"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 2);
        assert_eq!(
            shell.calls,
            vec![call("diff-index", &[b"--quiet", b"--cached", b"HEAD", b"--"])]
        );
    }

    #[test]
    fn resolve_word_splits_bases_and_remotes_for_read_tree() {
        let mut shell = ResolveRecorder::new(&[0, 1, 0], vec![Ok(b"tree\n".to_vec())]);
        let arguments: [&[u8]; 5] = [b"base1", b"base2", b"--", b"head", b"remote"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 0);
        assert_eq!(
            shell.calls,
            vec![
                call("diff-index", &[b"--quiet", b"--cached", b"HEAD", b"--"]),
                call("update-index", &[b"-q", b"--refresh"]),
                call(
                    "read-tree",
                    &[
                        b"-u",
                        b"-m",
                        b"--aggressive",
                        b"base1",
                        b"base2",
                        b"head",
                        b"remote"
                    ]
                ),
                call("write-tree", &[]),
            ]
        );
        assert_eq!(shell.out, vec![b"Trying simple merge.".to_vec()]);
    }

    #[test]
    fn resolve_stops_with_two_when_read_tree_fails() {
        let mut shell = ResolveRecorder::new(&[0, 0, 128], vec![]);
        let arguments: [&[u8]; 4] = [b"base", b"--", b"head", b"remote"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 2);
        assert!(shell.out.is_empty());
        assert_eq!(shell.calls.len(), 3);
    }

    #[test]
    fn resolve_runs_merge_index_after_write_tree_fails() {
        let mut shell = ResolveRecorder::new(&[0, 0, 0, 1], vec![Err(Error::Status(128))]);
        let arguments: [&[u8]; 4] = [b"base", b"--", b"head", b"remote"];
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 1);
        assert_eq!(shell.calls.len(), 5);
        assert_eq!(shell.calls[4], call("merge-index", &[b"-o", b"git-merge-one-file", b"-a"]));
        assert_eq!(
            shell.out,
            vec![
                b"Trying simple merge.".to_vec(),
                b"Simple merge failed, trying Automatic merge.".to_vec(),
            ]
        );

        let mut shell = ResolveRecorder::new(&[0, 0, 0, 0], vec![Err(Error::Status(128))]);
        assert_eq!(resolve(&arguments, &mut shell).unwrap(), 0);
    }

    #[test]
    fn strategy_arguments_match_the_shell_case_statement() {
        let (bases, head, remotes) =
            strategy_arguments(&[b"b1", b"b2", b"--", b"h", b"r1", b"r2"]);
        assert_eq!(bases, b"b1 b2 ".to_vec());
        assert_eq!(head, b"h".to_vec());
        assert_eq!(remotes, b"r1 r2 ".to_vec());

        let (bases, head, remotes) = strategy_arguments(&[b"b", b"--", b"", b"h", b""]);
        assert_eq!(bases, b"b ".to_vec());
        assert_eq!(head, b"h".to_vec());
        assert_eq!(remotes, b" ".to_vec());

        assert!(two_or_more_remotes(b"r1 r2 "));
        assert!(!two_or_more_remotes(b"r1 "));
        assert!(!two_or_more_remotes(b" "));
        assert!(!two_or_more_remotes(b""));
    }
}
