//! Binary-safe transport of keys and values between Rust and the web view.
//!
//! JSON cannot carry arbitrary bytes, so a byte string travels either as
//! `text` (when it is valid UTF-8 without control characters) or as `hex`.
//! The web view only ever puts these into text nodes.

use crate::error::{Result, ViewerError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Blob {
    /// Set when the bytes are displayable text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Lower-case hexadecimal of the bytes, set when they are not text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    /// Length in bytes of the whole value, including any part cut off.
    #[serde(default)]
    pub len: u64,
    /// True when only the start of the value is included.
    #[serde(default)]
    pub truncated: bool,
}

/// Valid UTF-8 with no control characters other than tab, LF and CR.
pub fn is_text(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(s) => !s.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r')),
        Err(_) => false,
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    b.chunks(2).map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?)).collect()
}

impl Blob {
    /// The whole byte string, never truncated. Used for key and field
    /// names, which have to round-trip exactly.
    pub fn full(bytes: &[u8]) -> Blob {
        Blob::limited(bytes, usize::MAX)
    }

    /// At most the first `limit` bytes. Text is cut at a character boundary.
    pub fn limited(bytes: &[u8], limit: usize) -> Blob {
        let len = bytes.len() as u64;
        if is_text(bytes) {
            // Checked above, so this cannot fail.
            let s = std::str::from_utf8(bytes).unwrap_or_default();
            if bytes.len() <= limit {
                return Blob { text: Some(s.to_string()), hex: None, len, truncated: false };
            }
            let mut cut = limit;
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            Blob { text: Some(s[..cut].to_string()), hex: None, len, truncated: true }
        } else {
            let cut = bytes.len().min(limit);
            Blob { text: None, hex: Some(to_hex(&bytes[..cut])), len, truncated: cut < bytes.len() }
        }
    }

    /// The bytes named by a blob that came back from the web view.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        if self.truncated {
            return Err(ViewerError::invalid("A truncated value cannot be used as a name or written back."));
        }
        match (&self.text, &self.hex) {
            (Some(t), None) => Ok(t.as_bytes().to_vec()),
            (None, Some(h)) => from_hex(h).ok_or_else(|| ViewerError::invalid("Not valid hexadecimal.")),
            _ => Err(ViewerError::invalid("A value needs exactly one of text or hex.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_binary_detection() {
        assert!(is_text(b"hello\tworld\r\n"));
        assert!(is_text("gi\u{00e1} tr\u{1ecb} \u{1f600}".as_bytes()));
        assert!(is_text(b""));
        assert!(!is_text(b"a\x00b"));
        assert!(!is_text(b"\xff\xfe"));
        assert!(!is_text(b"\x1b[31m"));
    }

    #[test]
    fn hex_round_trip() {
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(from_hex(&to_hex(&all)).unwrap(), all);
        assert_eq!(from_hex("0A0b").unwrap(), vec![10, 11]);
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn blobs_round_trip_exactly() {
        for bytes in [&b"user:1"[..], b"", b"\x00\x01\xff", "k\u{00e9}y".as_bytes(), b"a\r\nb"] {
            let b = Blob::full(bytes);
            assert_eq!(b.to_bytes().unwrap(), bytes);
            assert_eq!(b.len, bytes.len() as u64);
            assert!(!b.truncated);
            let json = serde_json::to_string(&b).unwrap();
            let back: Blob = serde_json::from_str(&json).unwrap();
            assert_eq!(back.to_bytes().unwrap(), bytes);
        }
    }

    #[test]
    fn truncation_keeps_characters_whole() {
        let s = "a\u{1f600}b"; // 1 + 4 + 1 bytes
        let b = Blob::limited(s.as_bytes(), 3);
        assert_eq!(b.text.as_deref(), Some("a"));
        assert!(b.truncated);
        assert_eq!(b.len, 6);
        assert!(b.to_bytes().is_err());
        let b = Blob::limited(&[0xff; 10], 4);
        assert_eq!(b.hex.as_deref(), Some("ffffffff"));
        assert!(b.truncated);
        let b = Blob::limited(b"abc", 3);
        assert!(!b.truncated);
    }

    #[test]
    fn malformed_input_blobs_are_refused() {
        let both = Blob { text: Some("a".into()), hex: Some("61".into()), len: 1, truncated: false };
        assert!(both.to_bytes().is_err());
        assert!(Blob::default().to_bytes().is_err());
        let bad = Blob { hex: Some("xyz".into()), ..Blob::default() };
        assert!(bad.to_bytes().is_err());
    }
}
