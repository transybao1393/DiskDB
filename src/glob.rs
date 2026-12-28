//! Redis glob patterns, as `MATCH` and `KEYS` take them.
//!
//! | Pattern | Matches |
//! |---|---|
//! | `*` | any run of bytes, also none |
//! | `?` | exactly one byte |
//! | `[abc]` | one byte that is `a`, `b` or `c` |
//! | `[a-z]` | one byte from `a` to `z` (a range written backwards, `[z-a]`, is the same range) |
//! | `[^a]` | one byte that the class without `^` would not match |
//! | `\x` | the byte `x` itself, inside a class too; a `\` that ends the pattern matches a `\` |
//!
//! Everything else matches itself. The whole text must match. Matching is
//! by bytes and looks at nothing but the bytes: the pattern and the text
//! need not be UTF-8, `?` takes one byte of a character of several, and
//! upper and lower case differ.
//!
//! The rules are those of Redis's `stringmatchlen`, including its corners:
//! a class that is never closed ends where the pattern ends, `[]` matches
//! nothing and `[^]` any one byte.
//!
//! The time a match takes is bounded by `pattern length × text length`: on
//! a mismatch the matcher goes back to the last `*` only, never to an
//! earlier one, which is enough because a later `*` can take whatever an
//! earlier one would have.

/// True if the whole of `text` matches `pattern`.
pub fn matches(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    // The pattern index after the last `*`, and the text index it is
    // being tried at.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let step = match pattern.get(p) {
            Some(b'*') => {
                star = Some((p + 1, t));
                p += 1;
                continue;
            }
            Some(b'?') => Some(p + 1),
            Some(b'[') => {
                let (matched, after) = class(pattern, p, text[t]);
                matched.then_some(after)
            }
            Some(b'\\') if p + 1 < pattern.len() => (pattern[p + 1] == text[t]).then_some(p + 2),
            Some(&literal) => (literal == text[t]).then_some(p + 1),
            None => None,
        };
        match (step, star) {
            (Some(next), _) => {
                p = next;
                t += 1;
            }
            // Let the last `*` take one byte more and try again after it.
            (None, Some((after_star, tried))) => {
                p = after_star;
                t = tried + 1;
                star = Some((after_star, tried + 1));
            }
            (None, None) => return false,
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}

/// Whether `byte` is in the class that opens at `pattern[open]` (a `[`),
/// and the pattern index after the class.
fn class(pattern: &[u8], open: usize, byte: u8) -> (bool, usize) {
    let mut i = open + 1;
    let negated = pattern.get(i) == Some(&b'^');
    if negated {
        i += 1;
    }
    let mut found = false;
    loop {
        match pattern.get(i) {
            // Never closed: the class ends with the pattern.
            None => break,
            Some(b']') => {
                i += 1;
                break;
            }
            Some(b'\\') if i + 1 < pattern.len() => {
                found |= pattern[i + 1] == byte;
                i += 2;
            }
            Some(&low) if pattern.get(i + 1) == Some(&b'-') && i + 2 < pattern.len() => {
                let high = pattern[i + 2];
                let (low, high) = if low <= high { (low, high) } else { (high, low) };
                found |= (low..=high).contains(&byte);
                i += 3;
            }
            Some(&literal) => {
                found |= literal == byte;
                i += 1;
            }
        }
    }
    (found != negated, i)
}

/// What every text that matches a pattern begins with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralPrefix {
    /// The bytes every match begins with: the pattern up to its first `*`,
    /// `?` or `[`, with the `\` of each escape taken out.
    pub bytes: Vec<u8>,
    /// True if the pattern has no `*`, `?` or `[` at all: it matches
    /// `bytes` and nothing else.
    pub exact: bool,
}

/// The literal start of `pattern`. A walk over sorted keys for the matches
/// of a pattern can begin at the first key that has the prefix and end at
/// the first that has not.
pub fn literal_prefix(pattern: &[u8]) -> LiteralPrefix {
    let mut bytes = Vec::new();
    let mut i = 0;
    while let Some(&byte) = pattern.get(i) {
        match byte {
            b'*' | b'?' | b'[' => return LiteralPrefix { bytes, exact: false },
            b'\\' if i + 1 < pattern.len() => {
                bytes.push(pattern[i + 1]);
                i += 2;
            }
            _ => {
                bytes.push(byte);
                i += 1;
            }
        }
    }
    LiteralPrefix { bytes, exact: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, text: &str) -> bool {
        matches(pattern.as_bytes(), text.as_bytes())
    }

    #[test]
    fn literals_stars_and_question_marks() {
        assert!(m("", ""));
        assert!(!m("", "a"));
        assert!(m("*", ""));
        assert!(m("*", "anything at all"));
        assert!(m("***", ""));
        assert!(m("abc", "abc"));
        assert!(!m("abc", "abcd"));
        assert!(!m("abc", "ab"));
        assert!(!m("abc", "ABC"));
        assert!(m("a*", "a"));
        assert!(m("a*", "abc"));
        assert!(!m("a*", "ba"));
        assert!(m("*c", "abc"));
        assert!(!m("*c", "abcd"));
        assert!(m("a*c", "ac"));
        assert!(m("a*c", "abbbc"));
        assert!(m("a*c", "acbc"));
        assert!(!m("a*c", "acb"));
        assert!(m("user:*:name", "user:42:name"));
        assert!(m("user:*:name", "user::name"));
        assert!(!m("user:*:name", "user:42:nam"));
        assert!(m("?", "a"));
        assert!(!m("?", ""));
        assert!(!m("?", "ab"));
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "ac"));
        assert!(m("h?llo", "hello"));
        assert!(m("h*llo", "heeeello"));
        assert!(m("*a*b*c*", "xxaxxbxxcxx"));
        assert!(!m("*a*b*c*", "xxaxxcxxbxx"));
        assert!(m("*ab", "aab"));
        assert!(m("*aab", "aaab"));
        assert!(m("a*a*a", "aaa"));
        assert!(!m("a*a*a", "aa"));
        assert!(m("*?", "a"));
        assert!(!m("*?", ""));
        assert!(m("?*?", "ab"));
        assert!(!m("?*?", "a"));
    }

    #[test]
    fn classes() {
        assert!(m("h[ae]llo", "hello"));
        assert!(m("h[ae]llo", "hallo"));
        assert!(!m("h[ae]llo", "hillo"));
        assert!(m("h[^e]llo", "hallo"));
        assert!(!m("h[^e]llo", "hello"));
        assert!(m("h[a-c]llo", "hbllo"));
        assert!(!m("h[a-c]llo", "hdllo"));
        // A range written backwards is the same range.
        assert!(m("h[c-a]llo", "hbllo"));
        assert!(m("[a-cx-z]", "y"));
        assert!(!m("[a-cx-z]", "m"));
        assert!(m("[^a-c]", "d"));
        assert!(!m("[^a-c]", "b"));
        // `!` does not negate, as in Redis.
        assert!(m("[!a]", "!"));
        assert!(m("[!a]", "a"));
        assert!(!m("[!a]", "b"));
        // A dash that is first or last is a dash.
        assert!(m("[-a]", "-"));
        // As in Redis, `-]` after a byte is a range up to `]`, and the
        // class is then one that is never closed.
        assert!(m("[a-]", "a"));
        assert!(m("[a-]", "]"));
        assert!(m("[a-]", "_"));
        assert!(!m("[a-]", "-"));
        assert!(!m("[a-]", "b"));
        // Empty classes.
        assert!(!m("[]", "a"));
        assert!(!m("[]", ""));
        assert!(!m("[]a]", "a"));
        assert!(m("[^]", "a"));
        assert!(m("[^]x", "ax"));
        // A class that is never closed ends with the pattern.
        assert!(m("[abc", "b"));
        assert!(!m("[abc", "d"));
        assert!(!m("[abc", "bc"));
        assert!(m("[a-", "a"));
        assert!(m("[a-", "-"));
        // A class takes exactly one byte.
        assert!(!m("[ab]", ""));
        assert!(!m("[ab]", "ab"));
        assert!(m("[ab][ab]", "ba"));
        assert!(m("*[0-9]", "key7"));
        assert!(!m("*[0-9]", "key"));
        assert!(m("key[0-9]*", "key7"));
        assert!(m("key[0-9]*", "key70000"));
    }

    #[test]
    fn escapes() {
        assert!(m(r"\*", "*"));
        assert!(!m(r"\*", "a"));
        assert!(!m(r"\*", ""));
        assert!(m(r"a\*b", "a*b"));
        assert!(!m(r"a\*b", "axb"));
        assert!(m(r"\?", "?"));
        assert!(!m(r"\?", "a"));
        assert!(m(r"\[a\]", "[a]"));
        assert!(!m(r"\[a\]", "a"));
        assert!(m(r"\\", "\\"));
        assert!(m(r"\a", "a"));
        // A backslash that ends the pattern is a backslash.
        assert!(m("a\\", "a\\"));
        assert!(!m("a\\", "a"));
        // Inside a class.
        assert!(m(r"[\]]", "]"));
        assert!(!m(r"[\]]", "\\"));
        assert!(m(r"[\\]", "\\"));
        assert!(m(r"[\-a]", "-"));
        assert!(m(r"[a\-z]", "-"));
        assert!(!m(r"[a\-z]", "m"));
        assert!(m(r"[\^a]", "^"));
        assert!(m(r"*\**", "a*b"));
        assert!(!m(r"*\**", "ab"));
    }

    #[test]
    fn bytes_that_are_not_text() {
        assert!(matches(b"\xff*", b"\xff\x00\x01"));
        assert!(matches(b"*\x00*", b"a\x00b"));
        assert!(!matches(b"*\x00*", b"ab"));
        assert!(matches(b"\x00\x00", b"\x00\x00"));
        assert!(!matches(b"\x00\x00", b"\x00"));
        assert!(matches(b"[\x00-\x1f]", b"\x07"));
        assert!(!matches(b"[\x00-\x1f]", b" "));
        assert!(matches(b"[^\x00-\x7f]", b"\xc3"));
        assert!(matches(b"[\x80-\xff][\x80-\xff]", "é".as_bytes()));
        // `?` is one byte, not one character.
        assert!(!matches(b"?", "é".as_bytes()));
        assert!(matches(b"??", "é".as_bytes()));
        assert!(matches("日*".as_bytes(), "日本語".as_bytes()));
        assert!(matches(b"a?b", b"a\nb"));
        assert!(matches(b"\r\n*", b"\r\nx"));
        let every: Vec<u8> = (0..=255).collect();
        assert!(matches(b"*", &every));
        assert!(matches(&[b'*', 0xfe, b'?'], &every));
        // Each byte matches itself, escaped or not; only a `[` alone, an
        // empty class that is never closed, matches nothing.
        for byte in 0..=255u8 {
            assert!(matches(&[b'\\', byte], &[byte]), "{}", byte);
            assert_eq!(matches(&[byte], &[byte]), byte != b'[', "{}", byte);
        }
    }

    #[test]
    fn a_pattern_of_many_stars_is_not_exponential() {
        let pattern = "a*".repeat(2000) + "b";
        let text = "a".repeat(20_000);
        let started = std::time::Instant::now();
        assert!(!matches(pattern.as_bytes(), text.as_bytes()));
        assert!(matches(pattern.as_bytes(), (text + "b").as_bytes()));
        // Bounded by pattern × text, 80 million steps here; Redis's own
        // matcher would not return.
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    /// The matcher against a plain recursive one, on every pattern and
    /// text of up to four symbols from a small alphabet.
    #[test]
    fn agrees_with_a_recursive_matcher() {
        fn slow(pattern: &[u8], text: &[u8]) -> bool {
            match pattern.first() {
                None => text.is_empty(),
                Some(b'*') => (0..=text.len()).any(|skip| slow(&pattern[1..], &text[skip..])),
                Some(b'?') => !text.is_empty() && slow(&pattern[1..], &text[1..]),
                Some(b'[') => {
                    if text.is_empty() {
                        return false;
                    }
                    let (matched, after) = class(pattern, 0, text[0]);
                    matched && slow(&pattern[after..], &text[1..])
                }
                Some(b'\\') if pattern.len() >= 2 => {
                    text.first() == Some(&pattern[1]) && slow(&pattern[2..], &text[1..])
                }
                Some(literal) => text.first() == Some(literal) && slow(&pattern[1..], &text[1..]),
            }
        }
        let symbols = [b'a', b'b', b'*', b'?', b'[', b']', b'^', b'-', b'\\'];
        let letters = [b'a', b'b', b'-', b']'];
        let mut patterns: Vec<Vec<u8>> = vec![vec![]];
        let mut level: Vec<Vec<u8>> = vec![vec![]];
        for _ in 0..4 {
            level = level
                .iter()
                .flat_map(|prefix| symbols.iter().map(move |&symbol| [prefix.as_slice(), &[symbol]].concat()))
                .collect();
            patterns.extend(level.iter().cloned());
        }
        let mut texts: Vec<Vec<u8>> = vec![vec![]];
        let mut level: Vec<Vec<u8>> = vec![vec![]];
        for _ in 0..4 {
            level = level
                .iter()
                .flat_map(|prefix| letters.iter().map(move |&letter| [prefix.as_slice(), &[letter]].concat()))
                .collect();
            texts.extend(level.iter().cloned());
        }
        for pattern in &patterns {
            for text in &texts {
                assert_eq!(
                    matches(pattern, text),
                    slow(pattern, text),
                    "pattern {:?}, text {:?}",
                    String::from_utf8_lossy(pattern),
                    String::from_utf8_lossy(text)
                );
            }
        }
    }

    #[test]
    fn the_literal_prefix_is_what_every_match_begins_with() {
        let prefix = |pattern: &str| {
            let found = literal_prefix(pattern.as_bytes());
            (String::from_utf8(found.bytes).unwrap(), found.exact)
        };
        assert_eq!(prefix("*"), (String::new(), false));
        assert_eq!(prefix(""), (String::new(), true));
        assert_eq!(prefix("user:*"), ("user:".to_string(), false));
        assert_eq!(prefix("user:?"), ("user:".to_string(), false));
        assert_eq!(prefix("user:[0-9]*"), ("user:".to_string(), false));
        assert_eq!(prefix("user:42"), ("user:42".to_string(), true));
        assert_eq!(prefix(r"a\*b*"), ("a*b".to_string(), false));
        assert_eq!(prefix(r"a\*b"), ("a*b".to_string(), true));
        assert_eq!(prefix(r"a\\*"), ("a\\".to_string(), false));
        assert_eq!(prefix("a\\"), ("a\\".to_string(), true));
        assert_eq!(prefix("*suffix"), (String::new(), false));
        assert_eq!(literal_prefix(b"\xff\x00*"), LiteralPrefix { bytes: vec![0xff, 0x00], exact: false });

        // Whatever matches has the prefix; an exact pattern matches only it.
        for pattern in ["user:*", r"a\*b*", "ab", r"a\?", "a[bc]d", "a?", "*", r"x\"] {
            let found = literal_prefix(pattern.as_bytes());
            for text in ["user:1", "user:", "use", "a*b", "a*bc", "ab", "abd", "acd", "a?", "ax", "", "x\\"] {
                if matches(pattern.as_bytes(), text.as_bytes()) {
                    assert!(text.as_bytes().starts_with(&found.bytes), "{:?} {:?}", pattern, text);
                    if found.exact {
                        assert_eq!(text.as_bytes(), found.bytes.as_slice(), "{:?} {:?}", pattern, text);
                    }
                }
            }
            if found.exact {
                assert!(matches(pattern.as_bytes(), &found.bytes), "{:?}", pattern);
            }
        }
    }
}
