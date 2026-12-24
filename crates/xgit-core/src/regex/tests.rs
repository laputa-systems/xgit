use super::*;

fn regex(pattern: &str, syntax: Syntax, flags: Flags) -> Regex {
    Regex::compile(pattern.as_bytes(), syntax, flags).unwrap_or_else(|error| panic!("{pattern}: {error:?}"))
}

fn find(pattern: &str, syntax: Syntax, flags: Flags, text: &[u8]) -> Option<Range<usize>> {
    regex(pattern, syntax, flags).find(text, LineStart::Yes).unwrap()
}

fn extended(pattern: &str, text: &str) -> Option<Range<usize>> {
    find(pattern, Syntax::Extended, Flags::default(), text.as_bytes())
}

fn basic(pattern: &str, text: &str) -> Option<Range<usize>> {
    find(pattern, Syntax::Basic, Flags::default(), text.as_bytes())
}

#[test]
fn the_match_is_the_leftmost_and_then_the_longest() {
    assert_eq!(extended("a|ab|abc", "xabcd"), Some(1..4));
    assert_eq!(extended("b+|a", "xabbb"), Some(1..2));
    assert_eq!(extended("(a|ab)(c|bcd)", "abcd"), Some(0..4));
    assert_eq!(extended("x*", "aaxx"), Some(0..0));
    assert_eq!(extended("(a*)+$", "baa"), Some(1..3));
    assert_eq!(extended("a$|b", "ab"), Some(1..2));
    assert_eq!(extended("^b", "ab"), None);
}

#[test]
fn intervals_count_and_nest() {
    assert_eq!(extended("a{2,3}", "aaaa"), Some(0..3));
    assert_eq!(extended("^(ab?){2}$", "aab"), Some(0..3));
    assert_eq!(extended("^a{0}b", "ab"), None);
    assert_eq!(extended("a{2,}", "baaa"), Some(1..4));
    assert_eq!(basic("^a\\(bc\\)\\{2\\}$", "abcbc"), Some(0..5));
}

#[test]
fn brackets_hold_classes_ranges_and_collating_symbols() {
    assert_eq!(extended("[]a]+", "x]a]"), Some(1..4));
    assert_eq!(extended("[^]a]", "]ab"), Some(2..3));
    assert_eq!(extended("[a-]+", "x-a-"), Some(1..4));
    assert_eq!(extended("[[:digit:]_]+", "a1_2"), Some(1..4));
    assert_eq!(extended("[[.-.]a]+", "b-a"), Some(1..3));
    assert_eq!(extended("[[=a=]]", "ba"), Some(1..2));
    assert_eq!(extended("[\\w]+", "a\\w"), Some(1..3));
    assert_eq!(extended("[\\]]", "\\]"), Some(0..2));
}

#[test]
fn basic_expressions_escape_their_operators() {
    assert_eq!(basic("a+", "aa+"), Some(1..3));
    assert_eq!(basic("a\\+", "aa+"), Some(0..2));
    assert_eq!(basic("*a", "a*a"), Some(1..3));
    assert_eq!(basic("^*a", "*a"), Some(0..2));
    assert_eq!(basic("a^b$c", "a^b$c"), Some(0..5));
    assert_eq!(basic("\\(^a\\|b$\\)", "cb"), Some(1..2));
    assert_eq!(basic("a\\|b", "xb"), Some(1..2));
}

#[test]
fn back_references_repeat_what_the_group_took() {
    assert_eq!(basic("\\(a*\\)b\\1$", "aabaa"), Some(0..5));
    assert_eq!(basic("^\\(a*\\)\\1$", "aaa"), None);
    assert_eq!(basic("\\(.\\)\\1", "abccd"), Some(2..4));
    let flags = Flags { ignore_case: true, ..Flags::default() };
    assert_eq!(find("\\(ab\\)\\1", Syntax::Basic, flags, b"xaBAb"), Some(1..5));
}

#[test]
fn newlines_and_line_starts_follow_the_flags() {
    let lines = Flags { newline: true, ..Flags::default() };
    let find = |pattern, text| find(pattern, Syntax::Extended, lines, text);
    assert_eq!(find("^b$", b"a\nb\nc"), Some(2..3));
    assert_eq!(find(".+", b"\nab\n"), Some(1..3));
    assert_eq!(find("[^a]", b"a\nb"), Some(2..3));
    assert_eq!(find("[[:space:]]", b"a\nb"), Some(1..2));
    assert_eq!(extended("a.b", "a\nb"), Some(0..3));
    assert_eq!(regex("^a", Syntax::Extended, lines).find(b"a\na", LineStart::No).unwrap(), Some(2..3));
    assert_eq!(regex("^a", Syntax::Extended, Flags::default()).find(b"a\na", LineStart::No).unwrap(), None);
}

#[test]
fn case_and_characters_follow_the_locale() {
    let folded = Flags { ignore_case: true, ..Flags::default() };
    assert_eq!(find("[a-c]x[^d]", Syntax::Extended, folded, b"BXDCxe"), Some(3..6));
    let utf8 = Flags { utf8: true, ..Flags::default() };
    assert_eq!(find("^.$", Syntax::Extended, utf8, "é".as_bytes()), Some(0..2));
    assert_eq!(find("^.$", Syntax::Extended, Flags::default(), "é".as_bytes()), None);
    assert_eq!(find("[a-é]é+", Syntax::Extended, utf8, "xéé".as_bytes()), Some(0..5));
    assert_eq!(find("É", Syntax::Extended, Flags { ignore_case: true, ..utf8 }, "é".as_bytes()), Some(0..2));
    assert_eq!(find("b.", Syntax::Extended, utf8, b"b\xff\xffbc"), Some(3..5));
    assert_eq!(find("\\(\u{e9}\\)\\1", Syntax::Basic, utf8, "éé".as_bytes()), Some(0..4));
}

#[test]
fn bytes_that_are_not_text_match_in_the_c_locale() {
    let regex = Regex::compile(b"^[\xf0-\xff]a", Syntax::Extended, Flags::default()).unwrap();
    assert!(regex.is_match(b"\xffa").unwrap());
    assert!(!regex.is_match(b"\xefa").unwrap());
}

#[test]
fn malformed_patterns_are_invalid() {
    let invalid = |syntax, pattern: &str| {
        let result = Regex::compile(pattern.as_bytes(), syntax, Flags::default());
        assert!(matches!(result, Err(CompileError::Invalid(_))), "{pattern}: {result:?}");
    };
    for pattern in [
        "", "(", "(a", "a|", "|a", "(|a)", "a||b", "a**", "a+?", "*a", "^*", "$+", "(*a)", "a|*b", "{1}", "a{1",
        "a{1a}", "a{2,1}", "a{256}", "a{1}{2}", "[", "[]", "[a", "[b-a]", "[a-c-e]", "[[:foo:]]", "[[:alpha:",
        "[[:alpha:]-z]", "[a-[:alpha:]]", "a\\",
    ] {
        invalid(Syntax::Extended, pattern);
    }
    for pattern in ["", "\\(a", "a\\)", "a**", "a\\{1", "\\{1\\}", "a\\|", "\\(a\\)\\2", "\\(\\1a\\)", "a\\+*"] {
        invalid(Syntax::Basic, pattern);
    }
}

#[test]
fn what_platforms_disagree_on_is_refused() {
    let refused = |syntax, pattern: &str| {
        let result = Regex::compile(pattern.as_bytes(), syntax, Flags::default());
        assert!(matches!(result, Err(CompileError::Unsupported(_))), "{pattern}: {result:?}");
    };
    for pattern in ["\\w", "\\<a", "(a)\\1", "a{,2}", "\\n", "[[:<:]]a", "[[.space.]]", "((a{255}){255}){255}"] {
        refused(Syntax::Extended, pattern);
    }
    for pattern in ["(^)?b", "(^|x)*b", "a(b|$)?", "((^)|a)*b", "(x*^)?b", "(()$)*b"] {
        refused(Syntax::Extended, pattern);
    }
    for pattern in ["(^x)?b", "(a^)?b", "(^|x)+b", "((^|x)a)*b"] {
        regex(pattern, Syntax::Extended, Flags::default());
    }
    for pattern in ["\\w", "\\+a", "\\|a", "a\\{,2\\}"] {
        refused(Syntax::Basic, pattern);
    }
    refused(Syntax::Extended, &"(".repeat(100_000));
}

#[test]
fn hostile_patterns_end_soon() {
    let text = vec![b'a'; 100_000];
    for pattern in ["(a*)*b", "(a|aa)+$b", "(a|a)*c", "((a*)*)*b", "(.*)(.*)(.*)(.*)(.*)x", "(a?){200}a{200}b"] {
        assert_eq!(regex(pattern, Syntax::Extended, Flags::default()).find(&text, LineStart::Yes).unwrap(), None);
    }
    let regex = regex("\\(a*\\)*\\1b", Syntax::Basic, Flags::default());
    assert!(matches!(regex.find(&text, LineStart::Yes), Err(Error::Unsupported(_))));
}

#[test]
fn the_environment_names_the_locale() {
    let utf8 = |variables: &[(&str, &str)]| {
        let mut environment = Environment::default();
        for &(name, value) in variables {
            environment.set(name, value);
        }
        uses_utf8(&environment)
    };
    assert!(utf8(&[("LANG", "en_US.UTF-8")]));
    assert!(utf8(&[("LC_ALL", ""), ("LC_CTYPE", "de_DE.utf8@euro"), ("LANG", "C")]));
    assert!(!utf8(&[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")]));
    assert!(!utf8(&[]));
}
