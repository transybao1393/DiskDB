//! RESP2 codec: encoding of requests and incremental, bounded parsing of
//! replies. The parser never trusts a length the peer sends: every length
//! is checked against a limit before anything is allocated for it.

use std::fmt;

/// Largest bulk string accepted in a reply (512 MiB, the Redis limit).
pub const MAX_BULK_LEN: usize = 512 * 1024 * 1024;
/// Largest number of elements accepted in one array.
pub const MAX_ARRAY_LEN: usize = 16 * 1024 * 1024;
/// Deepest nesting of arrays accepted.
pub const MAX_DEPTH: usize = 32;
/// Longest header or simple line accepted, without its CRLF.
pub const MAX_LINE_LEN: usize = 64 * 1024;

/// One reply value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Vec<u8>),
    /// The nil bulk string (`$-1`) or the nil array (`*-1`).
    Nil,
    Array(Vec<Value>),
}

impl Value {
    /// The bytes of a bulk or simple string.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bulk(b) => Some(b),
            Value::Simple(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// The bytes of a bulk or simple string, taken out of the value.
    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Value::Bulk(b) => Some(b),
            Value::Simple(s) => Some(s.into_bytes()),
            _ => None,
        }
    }

    /// A bulk or simple string as text, with invalid UTF-8 replaced.
    pub fn as_text(&self) -> Option<String> {
        self.as_bytes().map(|b| String::from_utf8_lossy(b).into_owned())
    }

    /// An integer reply, or a string that holds a decimal integer.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Bulk(b) => std::str::from_utf8(b).ok()?.parse().ok(),
            Value::Simple(s) => s.parse().ok(),
            _ => None,
        }
    }

    pub fn into_array(self) -> Option<Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn is_nil(&self) -> bool {
        matches!(self, Value::Nil)
    }
}

/// Why a reply could not be parsed. Any of these means the stream can no
/// longer be trusted and the connection must be dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RespError {
    UnknownType(u8),
    BadLength,
    TooLarge,
    TooDeep,
    LineTooLong,
    BadTerminator,
    BadInteger,
}

impl fmt::Display for RespError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RespError::UnknownType(b) => write!(f, "unknown reply type byte 0x{b:02x}"),
            RespError::BadLength => write!(f, "a length in the reply is not a valid number"),
            RespError::TooLarge => write!(f, "the reply is larger than the viewer accepts"),
            RespError::TooDeep => write!(f, "the reply is nested too deeply"),
            RespError::LineTooLong => write!(f, "a line in the reply is too long"),
            RespError::BadTerminator => write!(f, "a value in the reply does not end in CRLF"),
            RespError::BadInteger => write!(f, "an integer in the reply is not a valid number"),
        }
    }
}

impl std::error::Error for RespError {}

/// Encodes one request as an array of bulk strings.
pub fn encode_command<A: AsRef<[u8]>>(args: &[A], out: &mut Vec<u8>) {
    out.push(b'*');
    out.extend_from_slice(args.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    for a in args {
        let a = a.as_ref();
        out.push(b'$');
        out.extend_from_slice(a.len().to_string().as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
}

/// Outcome of looking at the bytes received so far.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    /// A whole value, and the number of bytes it took.
    Complete(Value, usize),
    /// More bytes are needed. The number is a lower bound on how many, so
    /// the reader can size its buffer for a large bulk string in one step.
    Incomplete(usize),
}

/// Parses one value from the start of `buf`.
pub fn parse(buf: &[u8]) -> Result<Parsed, RespError> {
    // First pass: walk the value without copying anything, to learn
    // whether it is complete. Only a complete value is built, so a large
    // reply that arrives in many reads is copied once, not once per read.
    let mut pos = 0;
    if parse_value(buf, &mut pos, 0, false)?.is_none() {
        return Ok(Parsed::Incomplete(pos.saturating_sub(buf.len()).max(1)));
    }
    let mut pos = 0;
    match parse_value(buf, &mut pos, 0, true)? {
        Some(v) => Ok(Parsed::Complete(v, pos)),
        None => Ok(Parsed::Incomplete(1)),
    }
}

/// Reads a line that ends in CRLF, starting at `*pos`. On success `*pos` is
/// moved past the CRLF. `Ok(None)` means the line is not complete yet.
fn read_line<'a>(buf: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>, RespError> {
    let start = *pos;
    let rest = &buf[start.min(buf.len())..];
    match rest.iter().position(|&b| b == b'\n') {
        Some(i) => {
            if i == 0 || rest[i - 1] != b'\r' {
                return Err(RespError::BadTerminator);
            }
            if i - 1 > MAX_LINE_LEN {
                return Err(RespError::LineTooLong);
            }
            *pos = start + i + 1;
            Ok(Some(&rest[..i - 1]))
        }
        None => {
            if rest.len() > MAX_LINE_LEN + 1 {
                return Err(RespError::LineTooLong);
            }
            Ok(None)
        }
    }
}

fn parse_len(line: &[u8]) -> Result<i64, RespError> {
    let s = std::str::from_utf8(line).map_err(|_| RespError::BadLength)?;
    if s.is_empty() || s.len() > 20 {
        return Err(RespError::BadLength);
    }
    s.parse::<i64>().map_err(|_| RespError::BadLength)
}

/// `Ok(None)` means incomplete; in that case `*pos` is left at the index
/// the buffer has to reach before another attempt can get further. With
/// `build` off nothing is allocated and the value returned is a placeholder.
fn parse_value(
    buf: &[u8],
    pos: &mut usize,
    depth: usize,
    build: bool,
) -> Result<Option<Value>, RespError> {
    if depth > MAX_DEPTH {
        return Err(RespError::TooDeep);
    }
    if *pos >= buf.len() {
        *pos = buf.len() + 1;
        return Ok(None);
    }
    let kind = buf[*pos];
    if !matches!(kind, b'+' | b'-' | b':' | b'$' | b'*') {
        return Err(RespError::UnknownType(kind));
    }
    let mut p = *pos + 1;
    let line = match read_line(buf, &mut p)? {
        Some(l) => l,
        None => {
            *pos = buf.len() + 1;
            return Ok(None);
        }
    };
    match kind {
        b'+' => {
            *pos = p;
            if !build {
                return Ok(Some(Value::Nil));
            }
            Ok(Some(Value::Simple(String::from_utf8_lossy(line).into_owned())))
        }
        b'-' => {
            *pos = p;
            if !build {
                return Ok(Some(Value::Nil));
            }
            Ok(Some(Value::Error(String::from_utf8_lossy(line).into_owned())))
        }
        b':' => {
            let s = std::str::from_utf8(line).map_err(|_| RespError::BadInteger)?;
            let n = s.parse::<i64>().map_err(|_| RespError::BadInteger)?;
            *pos = p;
            Ok(Some(Value::Int(n)))
        }
        b'$' => {
            let n = parse_len(line)?;
            if n == -1 {
                *pos = p;
                return Ok(Some(Value::Nil));
            }
            if n < 0 {
                return Err(RespError::BadLength);
            }
            let n = n as usize;
            if n > MAX_BULK_LEN {
                return Err(RespError::TooLarge);
            }
            let end = p + n;
            if buf.len() < end + 2 {
                *pos = end + 2;
                return Ok(None);
            }
            if &buf[end..end + 2] != b"\r\n" {
                return Err(RespError::BadTerminator);
            }
            *pos = end + 2;
            if !build {
                return Ok(Some(Value::Nil));
            }
            Ok(Some(Value::Bulk(buf[p..end].to_vec())))
        }
        _ => {
            let n = parse_len(line)?;
            if n == -1 {
                *pos = p;
                return Ok(Some(Value::Nil));
            }
            if n < 0 {
                return Err(RespError::BadLength);
            }
            let n = n as usize;
            if n > MAX_ARRAY_LEN {
                return Err(RespError::TooLarge);
            }
            // The claimed length is not trusted for the allocation.
            let mut items = Vec::with_capacity(if build { n.min(1024) } else { 0 });
            for _ in 0..n {
                match parse_value(buf, &mut p, depth + 1, build)? {
                    Some(v) => {
                        if build {
                            items.push(v);
                        }
                    }
                    None => {
                        *pos = p;
                        return Ok(None);
                    }
                }
            }
            *pos = p;
            Ok(Some(Value::Array(items)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(input: &[u8]) -> (Value, usize) {
        match parse(input).unwrap() {
            Parsed::Complete(v, n) => (v, n),
            Parsed::Incomplete(n) => panic!("incomplete, needs {n}"),
        }
    }

    #[test]
    fn encodes_binary_safe_commands() {
        let mut out = Vec::new();
        encode_command(&[&b"SET"[..], b"k\r\n", b"\x00\xff"], &mut out);
        assert_eq!(out, b"*3\r\n$3\r\nSET\r\n$3\r\nk\r\n\r\n$2\r\n\x00\xff\r\n");
        let mut out = Vec::new();
        encode_command::<&[u8]>(&[], &mut out);
        assert_eq!(out, b"*0\r\n");
    }

    #[test]
    fn parses_every_type() {
        assert_eq!(complete(b"+OK\r\n"), (Value::Simple("OK".into()), 5));
        assert_eq!(complete(b"-ERR no\r\n"), (Value::Error("ERR no".into()), 9));
        assert_eq!(complete(b":-42\r\n"), (Value::Int(-42), 6));
        assert_eq!(complete(b"$3\r\nabc\r\n"), (Value::Bulk(b"abc".to_vec()), 9));
        assert_eq!(complete(b"$0\r\n\r\n"), (Value::Bulk(vec![]), 6));
        assert_eq!(complete(b"$-1\r\n"), (Value::Nil, 5));
        assert_eq!(complete(b"*-1\r\n"), (Value::Nil, 5));
        assert_eq!(complete(b"*0\r\n"), (Value::Array(vec![]), 4));
        let (v, n) = complete(b"*2\r\n$1\r\n0\r\n*2\r\n$1\r\na\r\n:7\r\nextra");
        assert_eq!(n, 26);
        assert_eq!(
            v,
            Value::Array(vec![
                Value::Bulk(b"0".to_vec()),
                Value::Array(vec![Value::Bulk(b"a".to_vec()), Value::Int(7)]),
            ])
        );
    }

    #[test]
    fn bulk_strings_are_binary_safe() {
        let (v, _) = complete(b"$6\r\na\r\n\x00\xffb\r\n");
        assert_eq!(v, Value::Bulk(b"a\r\n\x00\xffb".to_vec()));
    }

    #[test]
    fn every_prefix_of_a_reply_is_incomplete() {
        let whole = b"*3\r\n$5\r\nhello\r\n:12\r\n*1\r\n+x\r\n";
        for cut in 0..whole.len() {
            match parse(&whole[..cut]).unwrap() {
                Parsed::Incomplete(n) => assert!(n >= 1, "cut {cut}"),
                Parsed::Complete(..) => panic!("prefix of {cut} bytes parsed as complete"),
            }
        }
        assert!(matches!(parse(whole).unwrap(), Parsed::Complete(_, n) if n == whole.len()));
    }

    #[test]
    fn incomplete_bulk_reports_how_much_is_missing() {
        assert_eq!(parse(b"$100\r\nabc").unwrap(), Parsed::Incomplete(99));
    }

    #[test]
    fn rejects_malformed_replies() {
        assert_eq!(parse(b"?what\r\n"), Err(RespError::UnknownType(b'?')));
        assert_eq!(parse(b"$abc\r\n"), Err(RespError::BadLength));
        assert_eq!(parse(b"$-2\r\n"), Err(RespError::BadLength));
        assert_eq!(parse(b"*-7\r\n"), Err(RespError::BadLength));
        assert_eq!(parse(b"$\r\n"), Err(RespError::BadLength));
        assert_eq!(parse(b":12x\r\n"), Err(RespError::BadInteger));
        assert_eq!(parse(b"$3\r\nabcXY"), Err(RespError::BadTerminator));
        assert_eq!(parse(b"+OK\n"), Err(RespError::BadTerminator));
        assert_eq!(parse(b"\n"), Err(RespError::UnknownType(b'\n')));
    }

    #[test]
    fn rejects_oversized_lengths_without_allocating() {
        assert_eq!(parse(b"$99999999999\r\n"), Err(RespError::TooLarge));
        assert_eq!(parse(b"*99999999999\r\n"), Err(RespError::TooLarge));
        assert_eq!(parse(b"$999999999999999999999999\r\n"), Err(RespError::BadLength));
        // A huge claimed array with no content is merely incomplete and must
        // not reserve memory for the claimed count.
        assert!(matches!(parse(b"*16000000\r\n"), Ok(Parsed::Incomplete(_))));
    }

    #[test]
    fn rejects_deep_nesting_and_long_lines() {
        let mut deep = Vec::new();
        for _ in 0..(MAX_DEPTH + 2) {
            deep.extend_from_slice(b"*1\r\n");
        }
        deep.extend_from_slice(b":1\r\n");
        assert_eq!(parse(&deep), Err(RespError::TooDeep));

        let mut long = vec![b'+'];
        long.extend(std::iter::repeat_n(b'a', MAX_LINE_LEN + 10));
        assert_eq!(parse(&long), Err(RespError::LineTooLong));
        long.extend_from_slice(b"\r\n");
        assert_eq!(parse(&long), Err(RespError::LineTooLong));
    }

    #[test]
    fn value_helpers() {
        assert_eq!(Value::Bulk(b"12".to_vec()).as_int(), Some(12));
        assert_eq!(Value::Int(3).as_int(), Some(3));
        assert_eq!(Value::Bulk(b"x".to_vec()).as_int(), None);
        assert_eq!(Value::Simple("OK".into()).as_text().as_deref(), Some("OK"));
        assert_eq!(Value::Bulk(vec![0xff]).as_text().as_deref(), Some("\u{fffd}"));
        assert!(Value::Nil.is_nil());
        assert_eq!(Value::Int(1).into_array(), None);
    }
}
