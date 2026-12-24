//! `git sh-i18n--envsubst`: substitute environment variables in translated shell strings.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::environment::Environment;
use xgit_core::{Error, Result};

use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    match arguments {
        [] => Err(failed("we won't substitute all variables on stdin for you")),
        [string] => {
            let variables = note_variables(string.as_os_str().as_bytes());
            let stdin = io::stdin();
            let mut handle = stdin.lock();
            let mut input = Vec::new();
            let read_error = handle.read_to_end(&mut input).err();
            let environment = &context.environment;
            let output = substitute(&input, &variables, |name| lookup(environment, name));
            context.write(&output)?;
            if read_error.is_some() {
                return Err(failed("error while reading standard input"));
            }
            Ok(0)
        }
        [flag, string] => {
            let mut output = Vec::new();
            print_variables(string.as_os_str().as_bytes(), &mut output);
            context.write(&output)?;
            if flag.as_os_str().as_bytes() != b"--variables" {
                return Err(failed("first argument must be --variables when two are given"));
            }
            Ok(0)
        }
        _ => Err(failed("too many arguments")),
    }
}

/// Upstream `error()` only reports the problem; `cmd_main` still returns success.
fn failed(message: &'static str) -> Error {
    Error::Failed { message: message.as_bytes().to_vec(), status: 0 }
}

fn lookup(environment: &Environment, name: &[u8]) -> Option<Vec<u8>> {
    let name = std::str::from_utf8(name).ok()?;
    environment.get(name).map(|value| value.as_bytes().to_vec())
}

fn is_variable_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_variable_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Every `$VARIABLE` or `${VARIABLE}` occurrence, in order, duplicates included.
fn variables_in(string: &[u8]) -> Vec<&[u8]> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < string.len() {
        let dollar = string[index];
        index += 1;
        if dollar != b'$' {
            continue;
        }
        if string.get(index) == Some(&b'{') {
            index += 1;
        }
        let start = index;
        let Some(&first) = string.get(index) else { continue };
        if !is_variable_start(first) {
            continue;
        }
        index += 1;
        while string.get(index).is_some_and(|&byte| is_variable_byte(byte)) {
            index += 1;
        }
        let end = index;
        if string[start - 1] == b'{' {
            if string.get(end) == Some(&b'}') {
                index = end + 1;
                found.push(&string[start..end]);
            }
        } else {
            found.push(&string[start..end]);
        }
    }
    found
}

fn note_variables(string: &[u8]) -> BTreeSet<Vec<u8>> {
    variables_in(string).into_iter().map(<[u8]>::to_vec).collect()
}

fn print_variables(string: &[u8], output: &mut Vec<u8>) {
    for variable in variables_in(string) {
        output.extend_from_slice(variable);
        output.push(b'\n');
    }
}

fn substitute(
    input: &[u8],
    variables: &BTreeSet<Vec<u8>>,
    mut lookup: impl FnMut(&[u8]) -> Option<Vec<u8>>,
) -> Vec<u8> {
    let mut output = Vec::new();
    let mut source = Input { bytes: input, next: 0, pushed: None };
    while let Some(byte) = source.getc() {
        if byte != b'$' {
            output.push(byte);
            continue;
        }
        let mut opening_brace = false;
        let mut closing_brace = false;
        let mut current = source.getc();
        if current == Some(b'{') {
            opening_brace = true;
            current = source.getc();
        }
        if let Some(first) = current.filter(|&byte| is_variable_start(byte)) {
            let mut buffer = vec![first];
            current = source.getc();
            while let Some(next) = current.filter(|&byte| is_variable_byte(byte)) {
                buffer.push(next);
                current = source.getc();
            }
            let mut valid;
            if opening_brace {
                if current == Some(b'}') {
                    closing_brace = true;
                    valid = true;
                } else {
                    valid = false;
                    source.ungetc(current);
                }
            } else {
                valid = true;
                source.ungetc(current);
            }
            if valid && !variables.contains(&buffer) {
                valid = false;
            }
            if valid {
                if let Some(value) = lookup(&buffer) {
                    output.extend_from_slice(&value);
                }
            } else {
                output.push(b'$');
                if opening_brace {
                    output.push(b'{');
                }
                output.extend_from_slice(&buffer);
                if closing_brace {
                    output.push(b'}');
                }
            }
        } else {
            source.ungetc(current);
            output.push(b'$');
            if opening_brace {
                output.push(b'{');
            }
        }
    }
    output
}

struct Input<'a> {
    bytes: &'a [u8],
    next: usize,
    pushed: Option<u8>,
}

impl Input<'_> {
    fn getc(&mut self) -> Option<u8> {
        if let Some(byte) = self.pushed.take() {
            return Some(byte);
        }
        let byte = self.bytes.get(self.next).copied()?;
        self.next += 1;
        Some(byte)
    }

    fn ungetc(&mut self, byte: Option<u8>) {
        if let Some(byte) = byte {
            self.pushed = Some(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(name: &[u8]) -> Option<Vec<u8>> {
        match name {
            b"x" => Some(b"hello".to_vec()),
            b"_u" => Some(b"U".to_vec()),
            b"empty" => Some(Vec::new()),
            _ => None,
        }
    }

    fn variables(string: &[u8]) -> BTreeSet<Vec<u8>> {
        note_variables(string)
    }

    #[test]
    fn prints_each_variable_occurrence_with_its_newline() {
        let mut output = Vec::new();
        print_variables(b"$x $x ${y} ${y} $1 $_u $x1 $X", &mut output);
        assert_eq!(output, b"x\nx\ny\ny\n_u\nx1\nX\n");
    }

    #[test]
    fn substitutes_only_the_named_variables() {
        let set = variables(b"$x $_u");
        let input = b"a $x ${x} $$x $$$x ${x}} $x_y ${x_y}";
        let output = substitute(input, &set, value);
        assert_eq!(output, b"a hello hello $hello $$hello hello} $x_y ${x_y}");
    }

    #[test]
    fn leaves_incomplete_or_non_variable_constructs_alone() {
        let set = variables(b"$x");
        for input in [&b"$"[..], b"$$", b"$1", b"${}", b"${x", b"${x }", b"${{x}"] {
            assert_eq!(substitute(input, &set, value), input, "{input:?}");
        }
        assert_eq!(substitute(b"${$x}", &set, value), b"${hello}");
    }

    #[test]
    fn removes_unset_variables_only_when_substitution_applies() {
        let set = variables(b"$x $missing $empty");
        assert_eq!(
            substitute(b"a $missing b $other c $empty d", &set, value),
            b"a  b $other c  d"
        );
        assert_eq!(substitute(b"a $x b", &BTreeSet::new(), value), b"a $x b");
    }
}
