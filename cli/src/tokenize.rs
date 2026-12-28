//! Splitting a typed line into command arguments, with the quoting rules of
//! `redis-cli`.
//!
//! - Arguments are separated by spaces or tabs.
//! - `"..."` may hold spaces and the escapes `\n`, `\r`, `\t`, `\b`, `\a`,
//!   `\\`, `\"` and `\xHH` (two hexadecimal digits, any byte). Any other
//!   escaped character stands for itself.
//! - `'...'` is literal; only `\'` is an escape.
//! - A closing quote must be followed by a space or the end of the line.

use std::fmt;

/// Why a line could not be split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenizeError {
    /// A quote was opened and never closed.
    UnbalancedQuotes,
    /// A closing quote is followed directly by another character.
    TextAfterQuote(usize),
}

impl fmt::Display for TokenizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenizeError::UnbalancedQuotes => write!(
                f,
                "unbalanced quotes: close the quote, or write \\\" for a quote inside \"...\""
            ),
            TokenizeError::TextAfterQuote(column) => write!(
                f,
                "column {column}: a closing quote must be followed by a space"
            ),
        }
    }
}

impl std::error::Error for TokenizeError {}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|d| d as u8)
}

/// Split `line` into arguments. An empty or blank line gives no arguments.
pub fn split_args(line: &str) -> Result<Vec<Vec<u8>>, TokenizeError> {
    let bytes = line.as_bytes();
    let mut args = Vec::new();
    let mut i = 0;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Ok(args);
        }
        let mut current = Vec::new();
        match bytes[i] {
            b'"' => {
                i += 1;
                loop {
                    let Some(&byte) = bytes.get(i) else {
                        return Err(TokenizeError::UnbalancedQuotes);
                    };
                    match byte {
                        b'\\' => {
                            let Some(&escaped) = bytes.get(i + 1) else {
                                return Err(TokenizeError::UnbalancedQuotes);
                            };
                            let hex_pair = if escaped == b'x' {
                                match (bytes.get(i + 2), bytes.get(i + 3)) {
                                    (Some(&h), Some(&l)) => hex(h).zip(hex(l)),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some((high, low)) = hex_pair {
                                current.push(high * 16 + low);
                                i += 4;
                                continue;
                            }
                            current.push(match escaped {
                                b'n' => b'\n',
                                b'r' => b'\r',
                                b't' => b'\t',
                                b'b' => 0x08,
                                b'a' => 0x07,
                                other => other,
                            });
                            i += 2;
                        }
                        b'"' => {
                            i += 1;
                            break;
                        }
                        other => {
                            current.push(other);
                            i += 1;
                        }
                    }
                }
                if i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    return Err(TokenizeError::TextAfterQuote(i + 1));
                }
            }
            b'\'' => {
                i += 1;
                loop {
                    let Some(&byte) = bytes.get(i) else {
                        return Err(TokenizeError::UnbalancedQuotes);
                    };
                    if byte == b'\\' && bytes.get(i + 1) == Some(&b'\'') {
                        current.push(b'\'');
                        i += 2;
                    } else if byte == b'\'' {
                        i += 1;
                        break;
                    } else {
                        current.push(byte);
                        i += 1;
                    }
                }
                if i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    return Err(TokenizeError::TextAfterQuote(i + 1));
                }
            }
            _ => {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    current.push(bytes[i]);
                    i += 1;
                }
            }
        }
        args.push(current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(line: &str) -> Vec<Vec<u8>> {
        split_args(line).unwrap()
    }

    fn strs(items: &[&str]) -> Vec<Vec<u8>> {
        items.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    #[test]
    fn splits_on_whitespace() {
        assert_eq!(split("SET  k\tv"), strs(&["SET", "k", "v"]));
        assert_eq!(split("  PING  "), strs(&["PING"]));
        assert!(split("").is_empty());
        assert!(split("   \t ").is_empty());
    }

    #[test]
    fn double_quotes_keep_spaces_and_decode_escapes() {
        assert_eq!(split(r#"SET k "a b""#), strs(&["SET", "k", "a b"]));
        assert_eq!(
            split(r#"ECHO "line1\nline2\ttab\r""#),
            strs(&["ECHO", "line1\nline2\ttab\r"])
        );
        assert_eq!(
            split(r#"ECHO "say \"hi\" \\ ok""#),
            strs(&["ECHO", r#"say "hi" \ ok"#])
        );
        assert_eq!(split(r#"ECHO """#), strs(&["ECHO", ""]));
        assert_eq!(split(r#"ECHO "\q""#), strs(&["ECHO", "q"]));
    }

    #[test]
    fn hex_escapes_give_any_byte() {
        assert_eq!(
            split(r#"SET k "\x00\xff\x41""#),
            vec![b"SET".to_vec(), b"k".to_vec(), vec![0x00, 0xff, 0x41]]
        );
        // Not two hex digits: the backslash escapes the x itself.
        assert_eq!(split(r#"ECHO "\xZZ""#), strs(&["ECHO", "xZZ"]));
        assert_eq!(split(r#"ECHO "\x4""#), strs(&["ECHO", "x4"]));
    }

    #[test]
    fn single_quotes_are_literal() {
        assert_eq!(
            split(r#"SET k 'a "b" \n c'"#),
            strs(&["SET", "k", r#"a "b" \n c"#])
        );
        assert_eq!(split(r"ECHO 'it\'s'"), strs(&["ECHO", "it's"]));
        assert_eq!(split("ECHO ''"), strs(&["ECHO", ""]));
    }

    #[test]
    fn quotes_inside_a_bare_word_are_ordinary_characters() {
        assert_eq!(split(r#"SET k a"b"#), strs(&["SET", "k", r#"a"b"#]));
    }

    #[test]
    fn keeps_utf8() {
        assert_eq!(
            split("SET chào \"thế giới\""),
            strs(&["SET", "chào", "thế giới"])
        );
    }

    #[test]
    fn reports_unbalanced_quotes() {
        assert_eq!(
            split_args(r#"SET k "abc"#),
            Err(TokenizeError::UnbalancedQuotes)
        );
        assert_eq!(
            split_args("SET k 'abc"),
            Err(TokenizeError::UnbalancedQuotes)
        );
        assert_eq!(
            split_args(r#"SET k "abc\"#),
            Err(TokenizeError::UnbalancedQuotes)
        );
    }

    #[test]
    fn reports_text_glued_to_a_closing_quote() {
        assert_eq!(
            split_args(r#"SET k "a"b"#),
            Err(TokenizeError::TextAfterQuote(10))
        );
        assert_eq!(
            split_args("SET k 'a'b"),
            Err(TokenizeError::TextAfterQuote(10))
        );
    }
}
