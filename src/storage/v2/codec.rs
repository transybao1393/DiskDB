//! Primitive encodings of storage format 2: varints, byte strings,
//! big-endian integers, sortable scores and strict stream IDs.
//!
//! Decoding never panics: every read is bounds-checked and a malformed input
//! is a [`DecodeError`].

use crate::data_types::StreamId;
use std::fmt;

/// Why some bytes are not a valid format-2 encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError {
    /// What is wrong.
    pub reason: &'static str,
    /// Offset, in the buffer being decoded, at which it was noticed.
    pub offset: usize,
}

impl DecodeError {
    pub fn new(reason: &'static str, offset: usize) -> DecodeError {
        DecodeError { reason, offset }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at byte {})", self.reason, self.offset)
    }
}

/// The longest encoding of a `u64` varint.
pub const MAX_VARINT_LEN: usize = 10;

/// Append `value` as an unsigned LEB128 varint in its shortest form.
pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Number of bytes [`put_varint`] writes for `value`.
pub fn varint_len(value: u64) -> usize {
    let bits = 64 - (value | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// Append `bytes` as a byte string: its length as a varint, then the bytes.
pub fn put_bstr(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Number of bytes [`put_bstr`] writes for a string of `len` bytes.
pub fn bstr_len(len: usize) -> usize {
    varint_len(len as u64) + len
}

/// Append `value` as 8 bytes, most significant first.
pub fn put_u64be(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// A cursor over bytes being decoded.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    /// Offset of the next byte to be read.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Number of bytes not yet read.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    pub fn error(&self, reason: &'static str) -> DecodeError {
        DecodeError::new(reason, self.pos)
    }

    /// Fail unless every byte has been read.
    pub fn finish(&self) -> Result<(), DecodeError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self.error("bytes left over after the record"))
        }
    }

    /// The next `len` bytes.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if len > self.remaining() {
            return Err(self.error("the record ends early"));
        }
        let bytes = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(bytes)
    }

    /// Everything not yet read.
    pub fn rest(&mut self) -> &'a [u8] {
        let bytes = &self.buf[self.pos..];
        self.pos = self.buf.len();
        bytes
    }

    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    /// A varint. Only the shortest encoding of a value is accepted.
    pub fn varint(&mut self) -> Result<u64, DecodeError> {
        let start = self.pos;
        let mut value: u64 = 0;
        for index in 0..MAX_VARINT_LEN {
            let Some(&byte) = self.buf.get(start + index) else {
                return Err(DecodeError::new("a varint ends early", start));
            };
            if index == MAX_VARINT_LEN - 1 && byte > 0x01 {
                return Err(DecodeError::new("a varint does not fit in 64 bits", start));
            }
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                if byte == 0 && index > 0 {
                    return Err(DecodeError::new("a varint is not in its shortest form", start));
                }
                self.pos = start + index + 1;
                return Ok(value);
            }
        }
        Err(DecodeError::new("a varint is longer than 10 bytes", start))
    }

    /// A byte string: a varint length, then that many bytes.
    pub fn bstr(&mut self) -> Result<&'a [u8], DecodeError> {
        let start = self.pos;
        let len = self.varint()?;
        if len > self.remaining() as u64 {
            return Err(DecodeError::new("a byte string is longer than the rest of the record", start));
        }
        self.take(len as usize)
    }

    /// 8 bytes, most significant first.
    pub fn u64be(&mut self) -> Result<u64, DecodeError> {
        let bytes = self.take(8)?;
        let mut word = [0u8; 8];
        word.copy_from_slice(bytes);
        Ok(u64::from_be_bytes(word))
    }
}

const SIGN_BIT: u64 = 0x8000_0000_0000_0000;

/// The sortable form of a score: as an unsigned integer (and so as 8
/// big-endian bytes) it orders the way [`f64::total_cmp`] orders the scores.
/// `-0.0` and `+0.0` stay distinct. NaN has no encoding and is `None`.
pub fn encode_score(score: f64) -> Option<u64> {
    if score.is_nan() {
        return None;
    }
    let bits = score.to_bits();
    Some(if bits >> 63 == 1 { !bits } else { bits ^ SIGN_BIT })
}

/// The score a sortable form stands for, or `None` if it is not one that
/// [`encode_score`] produces (it would be a NaN).
pub fn decode_score(encoded: u64) -> Option<f64> {
    let bits = if encoded >> 63 == 1 { encoded ^ SIGN_BIT } else { !encoded };
    let score = f64::from_bits(bits);
    if score.is_nan() {
        None
    } else {
        Some(score)
    }
}

/// The ID that `text` spells in strict-canonical form, that is exactly as
/// `format!("{}-{}", ms, seq)` writes it: no sign, no leading zeros, both
/// halves present and within `u64`. Anything else is `None`.
pub fn strict_stream_id(text: &[u8]) -> Option<StreamId> {
    let text = std::str::from_utf8(text).ok()?;
    let (ms, seq) = text.split_once('-')?;
    let id = StreamId { ms: strict_u64(ms)?, seq: strict_u64(seq)? };
    Some(id)
}

/// Decimal digits with no sign and no leading zero, within `u64`.
fn strict_u64(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) || (bytes.len() > 1 && bytes[0] == b'0') {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_len_matches_put_varint() {
        for value in [0, 1, 127, 128, 300, 16_383, 16_384, u64::from(u32::MAX), 1 << 32, 1 << 62, 1 << 63, u64::MAX] {
            let mut out = Vec::new();
            put_varint(&mut out, value);
            assert_eq!(out.len(), varint_len(value), "{}", value);
            assert_eq!(Reader::new(&out).varint(), Ok(value));
        }
    }

    #[test]
    fn strict_ids() {
        assert_eq!(strict_stream_id(b"5-1"), Some(StreamId { ms: 5, seq: 1 }));
        assert_eq!(strict_stream_id(b"0-0"), Some(StreamId { ms: 0, seq: 0 }));
        for bad in ["5", "05-1", "+5-1", "5-01", "abc", "", "-", "5-", "-5", "18446744073709551616-0", "1-2-3", " 1-2"] {
            assert_eq!(strict_stream_id(bad.as_bytes()), None, "{:?}", bad);
        }
    }
}
