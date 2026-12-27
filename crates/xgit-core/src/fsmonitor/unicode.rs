//! Composing the NFC spelling of a decomposed UTF-8 path, as macOS FSEvents paths are
//! reported with their on-disk spelling. Upstream `precompose_string_if_needed`.

fn compose_pair(base: char, mark: char) -> Option<char> {
    Some(match (base, mark) {
        ('A', '\u{300}') => 'À',
        ('E', '\u{300}') => 'È',
        ('I', '\u{300}') => 'Ì',
        ('O', '\u{300}') => 'Ò',
        ('U', '\u{300}') => 'Ù',
        ('a', '\u{300}') => 'à',
        ('e', '\u{300}') => 'è',
        ('i', '\u{300}') => 'ì',
        ('o', '\u{300}') => 'ò',
        ('u', '\u{300}') => 'ù',
        ('A', '\u{301}') => 'Á',
        ('C', '\u{301}') => 'Ć',
        ('E', '\u{301}') => 'É',
        ('I', '\u{301}') => 'Í',
        ('L', '\u{301}') => 'Ĺ',
        ('N', '\u{301}') => 'Ń',
        ('O', '\u{301}') => 'Ó',
        ('R', '\u{301}') => 'Ŕ',
        ('S', '\u{301}') => 'Ś',
        ('U', '\u{301}') => 'Ú',
        ('Y', '\u{301}') => 'Ý',
        ('Z', '\u{301}') => 'Ź',
        ('a', '\u{301}') => 'á',
        ('c', '\u{301}') => 'ć',
        ('e', '\u{301}') => 'é',
        ('i', '\u{301}') => 'í',
        ('l', '\u{301}') => 'ĺ',
        ('n', '\u{301}') => 'ń',
        ('o', '\u{301}') => 'ó',
        ('r', '\u{301}') => 'ŕ',
        ('s', '\u{301}') => 'ś',
        ('u', '\u{301}') => 'ú',
        ('y', '\u{301}') => 'ý',
        ('z', '\u{301}') => 'ź',
        ('A', '\u{302}') => 'Â',
        ('E', '\u{302}') => 'Ê',
        ('I', '\u{302}') => 'Î',
        ('O', '\u{302}') => 'Ô',
        ('U', '\u{302}') => 'Û',
        ('a', '\u{302}') => 'â',
        ('e', '\u{302}') => 'ê',
        ('i', '\u{302}') => 'î',
        ('o', '\u{302}') => 'ô',
        ('u', '\u{302}') => 'û',
        ('A', '\u{303}') => 'Ã',
        ('N', '\u{303}') => 'Ñ',
        ('O', '\u{303}') => 'Õ',
        ('a', '\u{303}') => 'ã',
        ('n', '\u{303}') => 'ñ',
        ('o', '\u{303}') => 'õ',
        ('A', '\u{304}') => 'Ā',
        ('E', '\u{304}') => 'Ē',
        ('I', '\u{304}') => 'Ī',
        ('O', '\u{304}') => 'Ō',
        ('U', '\u{304}') => 'Ū',
        ('a', '\u{304}') => 'ā',
        ('e', '\u{304}') => 'ē',
        ('i', '\u{304}') => 'ī',
        ('o', '\u{304}') => 'ō',
        ('u', '\u{304}') => 'ū',
        ('A', '\u{306}') => 'Ă',
        ('G', '\u{306}') => 'Ğ',
        ('a', '\u{306}') => 'ă',
        ('g', '\u{306}') => 'ğ',
        ('C', '\u{307}') => 'Ċ',
        ('E', '\u{307}') => 'Ė',
        ('G', '\u{307}') => 'Ġ',
        ('I', '\u{307}') => 'İ',
        ('Z', '\u{307}') => 'Ż',
        ('c', '\u{307}') => 'ċ',
        ('e', '\u{307}') => 'ė',
        ('g', '\u{307}') => 'ġ',
        ('z', '\u{307}') => 'ż',
        ('A', '\u{308}') => 'Ä',
        ('E', '\u{308}') => 'Ë',
        ('I', '\u{308}') => 'Ï',
        ('O', '\u{308}') => 'Ö',
        ('U', '\u{308}') => 'Ü',
        ('Y', '\u{308}') => 'Ÿ',
        ('a', '\u{308}') => 'ä',
        ('e', '\u{308}') => 'ë',
        ('i', '\u{308}') => 'ï',
        ('o', '\u{308}') => 'ö',
        ('u', '\u{308}') => 'ü',
        ('y', '\u{308}') => 'ÿ',
        ('A', '\u{30a}') => 'Å',
        ('a', '\u{30a}') => 'å',
        ('C', '\u{30c}') => 'Č',
        ('D', '\u{30c}') => 'Ď',
        ('E', '\u{30c}') => 'Ě',
        ('N', '\u{30c}') => 'Ň',
        ('R', '\u{30c}') => 'Ř',
        ('S', '\u{30c}') => 'Š',
        ('T', '\u{30c}') => 'Ť',
        ('Z', '\u{30c}') => 'Ž',
        ('c', '\u{30c}') => 'č',
        ('d', '\u{30c}') => 'ď',
        ('e', '\u{30c}') => 'ě',
        ('n', '\u{30c}') => 'ň',
        ('r', '\u{30c}') => 'ř',
        ('s', '\u{30c}') => 'š',
        ('t', '\u{30c}') => 'ť',
        ('z', '\u{30c}') => 'ž',
        ('C', '\u{327}') => 'Ç',
        ('S', '\u{327}') => 'Ş',
        ('T', '\u{327}') => 'Ţ',
        ('c', '\u{327}') => 'ç',
        ('s', '\u{327}') => 'ş',
        ('t', '\u{327}') => 'ţ',
        _ => return None,
    })
}

fn decode(bytes: &[u8]) -> Option<Vec<char>> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(text.chars().collect())
}

/// Returns the NFC spelling when the input is decomposed UTF-8 and differs from it.
pub fn compose(bytes: &[u8]) -> Option<Vec<u8>> {
    let input = decode(bytes)?;
    let mut out = String::new();
    let mut changed = false;
    for &ch in &input {
        let mut consumed = false;
        if (ch as u32) >= 0x300 && (ch as u32) <= 0x36f {
            if let Some(last) = out.chars().next_back()
                && let Some(composed) = compose_pair(last, ch)
            {
                out.pop();
                out.push(composed);
                changed = true;
                consumed = true;
            }
        }
        if !consumed {
            out.push(ch);
        }
    }
    (changed && out.as_bytes() != bytes).then(|| out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composed_forms_are_added_only_for_decomposed_input() {
        let nfd = "e\u{301}".as_bytes();
        assert_eq!(compose(nfd), Some("é".as_bytes().to_vec()));
        assert_eq!(compose("é".as_bytes()), None);
        assert_eq!(compose(b"plain/path/"), None);
        assert_eq!(compose(b"nfd/d_e\xcc\x81/"), Some("nfd/d_é/".as_bytes().to_vec()));
        assert_eq!(compose(b"\xff"), None);
    }
}
