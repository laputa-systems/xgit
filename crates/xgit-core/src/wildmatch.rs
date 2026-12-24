//! Shell-style pattern matching with Git's meaning of `*` and `**`.
//!
//! Ported from upstream `wildmatch.c`: written by Rich $alz, mirror!rs, Wed Nov 26 19:03:17
//! EST 1986; modified by Wayne Davison to special-case `/`, to make `**` work differently
//! than `*`, and to fix the character-class code.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub ignore_case: bool,
    /// `*`, `?` and `[]` do not match `/`; only `**` between slashes does.
    pub pathname: bool,
}

/// Whether `pattern` matches all of `text`. Upstream `wildmatch`.
pub fn matches(pattern: &[u8], text: &[u8], flags: Flags) -> bool {
    walk(pattern, text, flags) == Outcome::Match
}

/// The aborts tell an enclosing star that trying further positions is pointless, which
/// keeps matching from taking exponential time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Match,
    NoMatch,
    AbortAll,
    AbortToStarStar,
}

/// The byte at `index`, or 0 at the end; neither patterns nor paths contain NUL.
fn at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

fn is_special(byte: u8) -> bool {
    matches!(byte, b'*' | b'?' | b'[' | b'\\')
}

fn walk(pattern: &[u8], text: &[u8], flags: Flags) -> Outcome {
    let fold = |byte: u8| if flags.ignore_case { byte.to_ascii_lowercase() } else { byte };
    let (mut p, mut t) = (0, 0);
    while p < pattern.len() {
        let raw = pattern[p];
        if t >= text.len() && raw != b'*' {
            return Outcome::AbortAll;
        }
        let byte = fold(at(text, t));
        match raw {
            b'?' => {
                if flags.pathname && byte == b'/' {
                    return Outcome::NoMatch;
                }
            }
            b'*' => {
                let start = p;
                while at(pattern, p) == b'*' {
                    p += 1;
                }
                let rest = &pattern[p..];
                let double = p - start > 1;
                let whole_component = (start == 0 || pattern[start - 1] == b'/')
                    && (rest.is_empty() || rest[0] == b'/' || rest.starts_with(b"\\/"));
                let crosses = !flags.pathname || (double && whole_component);
                if flags.pathname
                    && crosses
                    && at(rest, 0) == b'/'
                    && walk(&rest[1..], &text[t..], flags) == Outcome::Match
                {
                    return Outcome::Match;
                }
                if rest.is_empty() {
                    let blocked = !crosses && text[t..].contains(&b'/');
                    return if blocked { Outcome::AbortToStarStar } else { Outcome::Match };
                }
                if !crosses && rest[0] == b'/' {
                    let Some(slash) = text[t..].iter().position(|&byte| byte == b'/') else {
                        return Outcome::AbortAll;
                    };
                    t += slash + 1;
                    p += 1;
                    continue;
                }
                return star(rest, &text[t..], crosses, flags);
            }
            b'[' => match class(pattern, p + 1, byte, flags) {
                Some((matched, end)) => {
                    if !matched || (flags.pathname && byte == b'/') {
                        return Outcome::NoMatch;
                    }
                    p = end;
                }
                None => return Outcome::AbortAll,
            },
            b'\\' => {
                p += 1;
                if byte != at(pattern, p) {
                    return Outcome::NoMatch;
                }
            }
            _ => {
                if byte != fold(raw) {
                    return Outcome::NoMatch;
                }
            }
        }
        p += 1;
        t += 1;
    }
    if t < text.len() { Outcome::NoMatch } else { Outcome::Match }
}

/// Matches what follows a star at each position the star can reach.
fn star(rest: &[u8], text: &[u8], crosses: bool, flags: Flags) -> Outcome {
    let fold = |byte: u8| if flags.ignore_case { byte.to_ascii_lowercase() } else { byte };
    let mut t = 0;
    while t < text.len() {
        if !is_special(rest[0]) {
            let wanted = fold(rest[0]);
            let reachable = text[t..].iter().take_while(|&&byte| crosses || byte != b'/');
            match reachable.map(|&byte| fold(byte)).position(|byte| byte == wanted) {
                Some(skipped) => t += skipped,
                // The literal may itself be the slash that stopped the scan.
                None => {
                    let stop = text[t..].iter().position(|&byte| !crosses && byte == b'/');
                    match stop {
                        Some(stop) if wanted == b'/' => t += stop,
                        _ if crosses => return Outcome::AbortAll,
                        _ => return Outcome::AbortToStarStar,
                    }
                }
            }
        }
        match walk(rest, &text[t..], flags) {
            Outcome::NoMatch if !crosses && text[t] == b'/' => return Outcome::AbortToStarStar,
            Outcome::NoMatch => {}
            Outcome::AbortToStarStar if crosses => {}
            outcome => return outcome,
        }
        t += 1;
    }
    Outcome::AbortAll
}

/// Tests `byte` against the class whose body starts at `p`. Returns the verdict and the
/// index of the closing bracket, or `None` when the class is malformed.
fn class(pattern: &[u8], mut p: usize, byte: u8, flags: Flags) -> Option<(bool, usize)> {
    let negated = matches!(at(pattern, p), b'!' | b'^');
    if negated {
        p += 1;
    }
    let mut matched = false;
    let mut previous = 0;
    let mut current = at(pattern, p);
    loop {
        match current {
            0 => return None,
            b'\\' => {
                p += 1;
                current = *pattern.get(p)?;
                matched |= byte == current;
            }
            b'-' if previous != 0 && !matches!(at(pattern, p + 1), 0 | b']') => {
                p += 1;
                let mut last = at(pattern, p);
                if last == b'\\' {
                    p += 1;
                    last = *pattern.get(p)?;
                }
                let range = previous..=last;
                matched |= range.contains(&byte)
                    || (flags.ignore_case && range.contains(&byte.to_ascii_uppercase()));
                current = 0;
            }
            b'[' if at(pattern, p + 1) == b':' => {
                let start = p + 2;
                let end = start + pattern.get(start..)?.iter().position(|&byte| byte == b']')?;
                if end > start && pattern[end - 1] == b':' {
                    matched |= named_class(&pattern[start..end - 1], byte, flags)?;
                    p = end;
                    current = 0;
                } else {
                    matched |= byte == b'[';
                }
            }
            _ => matched |= byte == current,
        }
        previous = current;
        p += 1;
        current = at(pattern, p);
        if current == b']' {
            return Some((matched != negated, p));
        }
    }
}

fn named_class(name: &[u8], byte: u8, flags: Flags) -> Option<bool> {
    Some(match name {
        b"alnum" => byte.is_ascii_alphanumeric(),
        b"alpha" => byte.is_ascii_alphabetic(),
        b"blank" => matches!(byte, b' ' | b'\t'),
        b"cntrl" => byte.is_ascii_control(),
        b"digit" => byte.is_ascii_digit(),
        b"graph" => byte.is_ascii_graphic(),
        b"lower" => byte.is_ascii_lowercase(),
        b"print" => byte.is_ascii_graphic() || byte == b' ',
        b"punct" => byte.is_ascii_punctuation(),
        b"space" => byte.is_ascii_whitespace() || byte == 0x0b,
        b"upper" => byte.is_ascii_uppercase() || (flags.ignore_case && byte.is_ascii_lowercase()),
        b"xdigit" => byte.is_ascii_hexdigit(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table in upstream t3070: results for wildmatch, iwildmatch, pathmatch and
    /// ipathmatch, then the text and the pattern.
    fn upstream_cases() -> Vec<(Vec<u8>, Vec<u8>, [bool; 4])> {
        include_str!("wildmatch-cases.tsv")
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                let results = fields.next().unwrap().as_bytes();
                let text = fields.next().unwrap().as_bytes().to_vec();
                let pattern = fields.next().unwrap().as_bytes().to_vec();
                (text, pattern, [0, 1, 2, 3].map(|index| results[index] == b'1'))
            })
            .collect()
    }

    #[test]
    fn every_case_of_t3070_agrees() {
        let modes = [(false, true), (true, true), (false, false), (true, false)];
        let cases = upstream_cases();
        assert!(cases.len() > 150, "{}", cases.len());
        for (text, pattern, expected) in cases {
            for ((ignore_case, pathname), expected) in modes.into_iter().zip(expected) {
                let flags = Flags { ignore_case, pathname };
                let shown = (String::from_utf8_lossy(&text), String::from_utf8_lossy(&pattern));
                assert_eq!(matches(&pattern, &text, flags), expected, "{shown:?} {flags:?}");
            }
        }
    }

    #[test]
    fn many_stars_do_not_take_exponential_time() {
        let pattern = [&b"*a".repeat(30)[..], b"c"].concat();
        for pathname in [false, true] {
            assert!(!matches(&pattern, &[b'a'; 400], Flags { ignore_case: false, pathname }));
        }
    }
}
