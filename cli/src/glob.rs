//! Redis-style glob patterns, used to filter keys on the client.
//!
//! `*` matches any run of bytes, `?` one byte, `[abc]`, `[a-z]` and `[^a]` a
//! class, and `\x` the character `x` itself.

/// True when all of `text` matches `pattern`.
pub fn matches(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    // Where to resume after the last `*`: (pattern index, text index).
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let step = match pattern.get(p) {
            Some(b'*') => {
                star = Some((p + 1, t));
                p += 1;
                continue;
            }
            Some(b'?') => Some(p + 1),
            Some(b'[') => match_class(pattern, p, text[t]),
            Some(b'\\') if p + 1 < pattern.len() => (pattern[p + 1] == text[t]).then_some(p + 2),
            Some(&literal) => (literal == text[t]).then_some(p + 1),
            None => None,
        };
        match (step, star) {
            (Some(next), _) => {
                p = next;
                t += 1;
            }
            (None, Some((after_star, from))) => {
                p = after_star;
                t = from + 1;
                star = Some((after_star, from + 1));
            }
            (None, None) => return false,
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// Match `byte` against the class that opens at `pattern[open]`. Returns the
/// index after the class when it matches.
fn match_class(pattern: &[u8], open: usize, byte: u8) -> Option<usize> {
    let mut i = open + 1;
    let negated = matches!(pattern.get(i), Some(b'^') | Some(b'!'));
    if negated {
        i += 1;
    }
    let mut found = false;
    let mut first = true;
    loop {
        let &current = pattern.get(i)?;
        if current == b']' && !first {
            break;
        }
        first = false;
        let low = if current == b'\\' && i + 1 < pattern.len() {
            i += 1;
            pattern[i]
        } else {
            current
        };
        if pattern.get(i + 1) == Some(&b'-') && pattern.get(i + 2).is_some_and(|&b| b != b']') {
            let high = pattern[i + 2];
            let (low, high) = if low <= high {
                (low, high)
            } else {
                (high, low)
            };
            found |= (low..=high).contains(&byte);
            i += 3;
        } else {
            found |= low == byte;
            i += 1;
        }
    }
    (found != negated).then_some(i + 1)
}

#[cfg(test)]
mod tests {
    use super::matches;

    fn m(pattern: &str, text: &str) -> bool {
        matches(pattern.as_bytes(), text.as_bytes())
    }

    #[test]
    fn literals_and_wildcards() {
        assert!(m("*", ""));
        assert!(m("*", "anything"));
        assert!(m("user:*", "user:1000"));
        assert!(!m("user:*", "session:1"));
        assert!(m("*:name", "user:1:name"));
        assert!(m("a*b*c", "aXXbYYc"));
        assert!(!m("a*b*c", "aXXbYY"));
        assert!(m("h?llo", "hello"));
        assert!(!m("h?llo", "hllo"));
        assert!(m("", ""));
        assert!(!m("", "a"));
        assert!(m("a**", "a"));
        assert!(m("*a*a*a*", "bababab"));
        assert!(!m("*a*a*a*a*", "bababab"));
    }

    #[test]
    fn classes() {
        assert!(m("h[ae]llo", "hello"));
        assert!(m("h[ae]llo", "hallo"));
        assert!(!m("h[ae]llo", "hillo"));
        assert!(m("h[^e]llo", "hallo"));
        assert!(!m("h[^e]llo", "hello"));
        assert!(m("k[a-c]", "kb"));
        assert!(!m("k[a-c]", "kd"));
        assert!(m("k[0-9]*", "k42"));
        assert!(m("k[]]", "k]"));
        // An unclosed class matches nothing.
        assert!(!m("k[ab", "ka"));
    }

    #[test]
    fn escapes() {
        assert!(m(r"a\*b", "a*b"));
        assert!(!m(r"a\*b", "aXb"));
        assert!(m(r"a\?", "a?"));
    }

    #[test]
    fn works_on_bytes() {
        assert!(matches(b"\xff*", b"\xff\x00\x01"));
        assert!(matches(b"?", b"\xff"));
    }
}
