//! The shell merge strategies, ported from upstream Git `git-merge-octopus.sh`,
//! `git-merge-one-file.sh` and `git-sh-setup.sh`.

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
    /// Runs `$(git <command> <arguments...>)`, returning its exit status with its standard
    /// output; `discard_stderr` is the script's `2>/dev/null`.
    fn capture_status(
        &mut self,
        _command: &str,
        _arguments: &[&[u8]],
        _discard_stderr: bool,
    ) -> Result<(u8, Vec<u8>)> {
        Err(crate::Error::unsupported("capturing a command's exit status"))
    }
    /// `${NAME}`, or `None` when unset.
    fn variable(&self, _name: &[u8]) -> Option<Vec<u8>> {
        None
    }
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

/// The `LONG_USAGE` of `git-merge-octopus.sh`, without the final newline that `echo` adds.
pub fn octopus_usage() -> Vec<u8> {
    b"usage: git merge-octopus ".to_vec()
}

/// `git merge-octopus`, as upstream's `git-merge-octopus.sh` does after `git-sh-setup.sh`
/// handles `-h`.
pub fn octopus(arguments: &[&[u8]], shell: &mut impl Shell) -> Result<u8> {
    let mut sep_seen: &[u8] = b"";
    let mut head: Vec<u8> = Vec::new();
    let mut remotes: Vec<u8> = Vec::new();
    for arg in arguments {
        let joint = join(&[b",", sep_seen, b",", &head, b",", arg, b","]);
        if joint.ends_with(b",--,") {
            sep_seen = b"yes";
        } else if joint.starts_with(b",yes,,") {
            head = (*arg).to_vec();
        } else if joint.starts_with(b",yes,") {
            remotes.extend_from_slice(arg);
            remotes.push(b' ');
        }
    }
    if !remotes.iter().enumerate().any(|(at, &byte)| byte == b' ' && at > 0 && at + 1 < remotes.len()) {
        return Ok(2);
    }

    let quiet_diff: [&[u8]; 4] = [b"--quiet", b"--cached", b"HEAD", b"--"];
    if shell.git("diff-index", &quiet_diff)? != 0 {
        shell.echo(b"Error: Your local changes to the following files would be overwritten by merge")?;
        let (_, output) = shell.capture_status(
            "diff-index",
            &[b"--cached", b"--name-only", b"HEAD", b"--"],
            false,
        )?;
        if !output.is_empty() {
            let mut lines: Vec<&[u8]> = output.split(|&byte| byte == b'\n').collect();
            if output.ends_with(b"\n") {
                lines.pop();
            }
            for line in lines {
                let mut indented = b"    ".to_vec();
                indented.extend_from_slice(line);
                shell.echo(&indented)?;
            }
        }
        return Ok(2);
    }

    let mut rev_args: Vec<&[u8]> = vec![b"--verify", b"-q"];
    rev_args.extend(shell_words(&head));
    let (_, output) = shell.capture_status("rev-parse", &rev_args, false)?;
    let mut mrc = trimmed(output);
    let (_, output) = shell.capture_status("write-tree", &[], false)?;
    let mut mrt = trimmed(output);

    let tokens: Vec<Vec<u8>> = shell_words(&remotes).into_iter().map(Vec::from).collect();
    let mut non_ff_merge = false;
    let mut octopus_failure = 0u8;
    for sha1 in &tokens {
        if octopus_failure == 1 {
            shell.echo(b"Automated merge did not work.")?;
            shell.echo(b"Should not be doing an octopus.")?;
            return Ok(2);
        }
        let pretty = pretty_name(shell, sha1);
        let mut base_args: Vec<&[u8]> = vec![b"--all", sha1];
        base_args.extend(shell_words(&mrc));
        let (status, output) = shell.capture_status("merge-base", &base_args, false)?;
        if status != 0 {
            shell.error(&join(&[b"Unable to find common commit with ", &pretty]))?;
            return Ok(1);
        }
        let common = trimmed(output);
        if contains_line(&common, sha1) {
            shell.echo(&join(&[b"Already up to date with ", &pretty]))?;
            continue;
        }
        let left = [common.as_slice(), b",", if non_ff_merge { b"1" } else { b"0" }].concat();
        let right = [mrc.as_slice(), b",0"].concat();
        if left == right {
            shell.echo(&join(&[b"Fast-forwarding to: ", &pretty]))?;
            let mut args: Vec<&[u8]> = vec![b"-u", b"-m"];
            args.extend(shell_words(&head));
            args.push(sha1);
            let status = shell.git("read-tree", &args)?;
            if status != 0 {
                return Ok(status);
            }
            mrc = sha1.clone();
            let (_, output) = shell.capture_status("write-tree", &[], false)?;
            mrt = trimmed(output);
            continue;
        }

        non_ff_merge = true;
        shell.echo(&join(&[b"Trying simple merge with ", &pretty]))?;
        let mut args: Vec<&[u8]> = vec![b"-u", b"-m", b"--aggressive"];
        args.extend(shell_words(&common));
        args.extend(shell_words(&mrt));
        args.push(sha1);
        if shell.git("read-tree", &args)? != 0 {
            return Ok(2);
        }
        let (status, output) = shell.capture_status("write-tree", &[], true)?;
        let mut next = trimmed(output);
        if status != 0 {
            shell.echo(b"Simple merge did not work, trying automatic merge.")?;
            if shell.git("merge-index", &[b"-o", b"git-merge-one-file", b"-a"])? != 0 {
                octopus_failure = 1;
            }
            let (_, output) = shell.capture_status("write-tree", &[], true)?;
            next = trimmed(output);
        }
        mrc.push(b' ');
        mrc.extend_from_slice(sha1);
        mrt = next;
    }
    Ok(octopus_failure)
}

fn pretty_name(shell: &impl Shell, sha1: &[u8]) -> Vec<u8> {
    let lookup = |name: &[u8]| shell.variable(name).filter(|value| !value.is_empty());
    let mut pretty = lookup(&join(&[b"GITHEAD_", sha1])).unwrap_or_else(|| sha1.to_vec());
    if pretty == sha1 {
        let upper: Vec<u8> = sha1.iter().map(|&byte| byte.to_ascii_uppercase()).collect();
        if let Some(value) = lookup(&join(&[b"GITHEAD_", &upper])) {
            pretty = value;
        }
    }
    pretty
}

fn contains_line(haystack: &[u8], line: &[u8]) -> bool {
    let mut wrapped = Vec::with_capacity(haystack.len() + 2);
    wrapped.push(b'\n');
    wrapped.extend_from_slice(haystack);
    wrapped.push(b'\n');
    let needle = join(&[b"\n", line, b"\n"]);
    wrapped.windows(needle.len()).any(|window| window == needle)
}

fn shell_words(text: &[u8]) -> Vec<&[u8]> {
    text.split(|&byte| matches!(byte, b' ' | b'\t' | b'\n'))
        .filter(|word| !word.is_empty())
        .collect()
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

    struct OctopusShell {
        commands: Vec<(String, Vec<Vec<u8>>, Option<bool>)>,
        responses: std::collections::VecDeque<(u8, Vec<u8>)>,
        variables: Vec<(Vec<u8>, Vec<u8>)>,
        out: Vec<Vec<u8>>,
        err: Vec<Vec<u8>>,
    }

    impl OctopusShell {
        fn new(responses: &[(u8, &[u8])]) -> Self {
            Self {
                commands: Vec::new(),
                responses: responses.iter().map(|(status, output)| (*status, output.to_vec())).collect(),
                variables: Vec::new(),
                out: Vec::new(),
                err: Vec::new(),
            }
        }

        fn record(
            &mut self,
            command: &str,
            arguments: &[&[u8]],
            capture: Option<bool>,
        ) -> (u8, Vec<u8>) {
            self.commands.push((command.to_owned(), arguments.iter().map(|a| a.to_vec()).collect(), capture));
            self.responses.pop_front().unwrap_or((0, Vec::new()))
        }
    }

    impl Shell for OctopusShell {
        fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
            Ok(self.record(command, arguments, None).0)
        }

        fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
            Ok(self.record(command, arguments, Some(false)).1)
        }

        fn capture_status(
            &mut self,
            command: &str,
            arguments: &[&[u8]],
            discard_stderr: bool,
        ) -> Result<(u8, Vec<u8>)> {
            Ok(self.record(command, arguments, Some(discard_stderr)))
        }

        fn variable(&self, name: &[u8]) -> Option<Vec<u8>> {
            self.variables.iter().find(|(key, _)| key.as_slice() == name).map(|(_, value)| value.clone())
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
    fn octopus_usage_keeps_the_script_name_and_trailing_space() {
        assert_eq!(octopus_usage(), b"usage: git merge-octopus ".to_vec());
    }

    #[test]
    fn octopus_requires_at_least_two_remotes() {
        let mut shell = OctopusShell::new(&[]);
        assert_eq!(octopus(&[b"base", b"--", b"HEAD", b"one"], &mut shell).unwrap(), 2);
        assert_eq!(octopus(&[b"base", b"--", b"HEAD"], &mut shell).unwrap(), 2);
        assert_eq!(octopus(&[], &mut shell).unwrap(), 2);
        assert!(shell.commands.is_empty());
    }

    #[test]
    fn octopus_reports_local_changes_indented() {
        let mut shell = OctopusShell::new(&[(1, b""), (0, b"one\ntwo\n")]);
        let args: [&[u8]; 5] = [b"base", b"--", b"HEAD", b"a1", b"a2"];
        assert_eq!(octopus(&args, &mut shell).unwrap(), 2);
        assert_eq!(
            shell.out,
            vec![
                b"Error: Your local changes to the following files would be overwritten by merge".to_vec(),
                b"    one".to_vec(),
                b"    two".to_vec(),
            ]
        );
        assert_eq!(shell.commands[0].1, vec![b"--quiet".to_vec(), b"--cached".to_vec(), b"HEAD".to_vec(), b"--".to_vec()]);
        assert_eq!(
            shell.commands[1].1,
            vec![b"--cached".to_vec(), b"--name-only".to_vec(), b"HEAD".to_vec(), b"--".to_vec()]
        );
    }

    #[test]
    fn octopus_fast_forwards_then_merges_with_pretty_names() {
        let mut shell = OctopusShell::new(&[
            (0, b""),
            (0, b"h\n"),
            (0, b"t0\n"),
            (0, b"h\n"),
            (0, b""),
            (0, b"t1\n"),
            (0, b"base\n"),
            (0, b""),
            (0, b"t2\n"),
        ]);
        shell.variables.push((b"GITHEAD_S1".to_vec(), b"topic-one".to_vec()));
        shell.variables.push((b"GITHEAD_s2".to_vec(), b"topic-two".to_vec()));
        let args: [&[u8]; 5] = [b"base", b"--", b"HEAD", b"s1", b"s2"];
        assert_eq!(octopus(&args, &mut shell).unwrap(), 0);
        assert_eq!(
            shell.out,
            vec![b"Fast-forwarding to: topic-one".to_vec(), b"Trying simple merge with topic-two".to_vec()]
        );
        assert_eq!(shell.commands[3].1, vec![b"--all".to_vec(), b"s1".to_vec(), b"h".to_vec()]);
        assert_eq!(
            shell.commands[4].1,
            vec![b"-u".to_vec(), b"-m".to_vec(), b"HEAD".to_vec(), b"s1".to_vec()]
        );
        assert_eq!(shell.commands[6].1, vec![b"--all".to_vec(), b"s2".to_vec(), b"s1".to_vec()]);
        assert_eq!(
            shell.commands[7].1,
            vec![
                b"-u".to_vec(),
                b"-m".to_vec(),
                b"--aggressive".to_vec(),
                b"base".to_vec(),
                b"t1".to_vec(),
                b"s2".to_vec(),
            ]
        );
    }

    #[test]
    fn octopus_stops_after_a_failed_automatic_merge() {
        let mut shell = OctopusShell::new(&[
            (0, b""),
            (0, b"head\n"),
            (0, b"t0\n"),
            (0, b"base\n"),
            (0, b""),
            (128, b""),
            (1, b""),
            (128, b""),
        ]);
        let args: [&[u8]; 5] = [b"base", b"--", b"HEAD", b"a1", b"a2"];
        assert_eq!(octopus(&args, &mut shell).unwrap(), 2);
        assert_eq!(
            shell.out,
            vec![
                b"Trying simple merge with a1".to_vec(),
                b"Simple merge did not work, trying automatic merge.".to_vec(),
                b"Automated merge did not work.".to_vec(),
                b"Should not be doing an octopus.".to_vec(),
            ]
        );
        assert_eq!(shell.commands[6].0, "merge-index");
        assert_eq!(
            shell.commands[6].1,
            vec![b"-o".to_vec(), b"git-merge-one-file".to_vec(), b"-a".to_vec()]
        );
        assert_eq!(shell.commands[5].2, Some(true));
        assert_eq!(shell.commands[7].2, Some(true));
        assert_eq!(shell.commands.len(), 8);
    }

    #[test]
    fn octopus_skips_heads_already_in_the_merge_bases() {
        let mut shell = OctopusShell::new(&[
            (0, b""),
            (0, b"h\n"),
            (0, b"t0\n"),
            (0, b"a1\n"),
            (0, b"a2\n"),
        ]);
        let args: [&[u8]; 4] = [b"--", b"HEAD", b"a1", b"a2"];
        assert_eq!(octopus(&args, &mut shell).unwrap(), 0);
        assert_eq!(
            shell.out,
            vec![b"Already up to date with a1".to_vec(), b"Already up to date with a2".to_vec()]
        );
    }

    #[test]
    fn octopus_reports_a_missing_common_commit() {
        let mut shell = OctopusShell::new(&[(0, b""), (0, b"h\n"), (0, b"t0\n"), (1, b"")]);
        shell.variables.push((b"GITHEAD_a1".to_vec(), b"topic".to_vec()));
        let args: [&[u8]; 4] = [b"--", b"HEAD", b"a1", b"a2"];
        assert_eq!(octopus(&args, &mut shell).unwrap(), 1);
        assert_eq!(shell.err, vec![b"Unable to find common commit with topic".to_vec()]);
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
