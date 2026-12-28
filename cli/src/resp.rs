//! RESP2 (the Redis protocol, version 2): encoding requests and decoding
//! replies.
//!
//! A request is an array of bulk strings. A reply is one of five types, which
//! [`Value`] mirrors. The decoder never trusts a length the server declares:
//! memory grows with the bytes that actually arrive, nesting is bounded, and
//! malformed input is an error, never a panic.

use std::fmt;
use std::io::{self, BufRead, Read};

/// Deepest nesting of arrays the decoder accepts.
pub const MAX_DEPTH: usize = 64;
/// Longest header, simple-string or error line the decoder accepts, in bytes.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Largest bulk string the decoder accepts (the limit of Redis itself).
pub const MAX_BULK_BYTES: i64 = 512 * 1024 * 1024;
/// Most elements one array may declare.
pub const MAX_ARRAY_ELEMENTS: i64 = 64 * 1024 * 1024;

/// One reply from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// `+OK`: a status line.
    Simple(String),
    /// `-ERR ...`: an error reply.
    Error(String),
    /// `:42`
    Integer(i64),
    /// `$5\r\nhello`: a string, which may hold any bytes.
    Bulk(Vec<u8>),
    /// `$-1` or `*-1`: no value.
    Nil,
    /// `*2 ...`: an array of replies.
    Array(Vec<Value>),
}

impl Value {
    /// True for an error reply.
    pub fn is_error(&self) -> bool {
        matches!(self, Value::Error(_))
    }

    /// The bytes of a bulk or simple string.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bulk(b) => Some(b),
            Value::Simple(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// A bulk or simple string as text (invalid UTF-8 is replaced), or an
    /// integer in decimal.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::Bulk(b) => Some(String::from_utf8_lossy(b).into_owned()),
            Value::Simple(s) => Some(s.clone()),
            Value::Integer(i) => Some(i.to_string()),
            _ => None,
        }
    }

    /// The integer of an integer reply, or of a string that holds one.
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Value::Integer(i) => Some(*i),
            Value::Bulk(b) => std::str::from_utf8(b).ok()?.parse().ok(),
            Value::Simple(s) => s.parse().ok(),
            _ => None,
        }
    }

    /// The elements of an array reply.
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }
}

/// Why a reply could not be decoded.
#[derive(Debug)]
pub enum DecodeError {
    /// The transport failed, or ended in the middle of a reply.
    Io(io::Error),
    /// The bytes are not RESP2.
    Protocol(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Io(e) => write!(f, "{e}"),
            DecodeError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<io::Error> for DecodeError {
    fn from(e: io::Error) -> Self {
        DecodeError::Io(e)
    }
}

fn protocol<T>(message: impl Into<String>) -> Result<T, DecodeError> {
    Err(DecodeError::Protocol(message.into()))
}

/// Append one request, an array of bulk strings, to `out`.
pub fn encode_command<A: AsRef<[u8]>>(args: &[A], out: &mut Vec<u8>) {
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        let arg = arg.as_ref();
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
}

/// Read one line that ends in `\r\n`, without the terminator.
fn read_line<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, DecodeError> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE_BYTES as u64 + 2)
        .read_until(b'\n', &mut line)?;
    if read == 0 {
        return Err(DecodeError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection was closed",
        )));
    }
    if line.last() != Some(&b'\n') {
        if line.len() >= MAX_LINE_BYTES + 2 {
            return protocol(format!("a line is longer than {MAX_LINE_BYTES} bytes"));
        }
        return Err(DecodeError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection was closed in the middle of a reply",
        )));
    }
    line.pop();
    if line.pop() != Some(b'\r') {
        return protocol("a line does not end in CR LF");
    }
    Ok(line)
}

/// Parse a length or integer field: an optional `-`, then decimal digits.
fn parse_int(field: &[u8], what: &str) -> Result<i64, DecodeError> {
    let text = std::str::from_utf8(field).ok().filter(|t| {
        let digits = t.strip_prefix('-').unwrap_or(t);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    match text.and_then(|t| t.parse::<i64>().ok()) {
        Some(n) => Ok(n),
        None => protocol(format!(
            "invalid {what} {:?}",
            String::from_utf8_lossy(&field[..field.len().min(40)])
        )),
    }
}

/// Read one complete reply from `reader`, blocking until it has arrived.
///
/// After an error the stream is at an unknown position and must not be used
/// for another reply.
pub fn read_value<R: BufRead>(reader: &mut R) -> Result<Value, DecodeError> {
    read_nested(reader, 0)
}

fn read_nested<R: BufRead>(reader: &mut R, depth: usize) -> Result<Value, DecodeError> {
    let line = read_line(reader)?;
    let Some((&kind, rest)) = line.split_first() else {
        return protocol("an empty line where a reply should start");
    };
    match kind {
        b'+' => Ok(Value::Simple(String::from_utf8_lossy(rest).into_owned())),
        b'-' => Ok(Value::Error(String::from_utf8_lossy(rest).into_owned())),
        b':' => Ok(Value::Integer(parse_int(rest, "integer")?)),
        b'$' => {
            let len = parse_int(rest, "bulk length")?;
            if len == -1 {
                return Ok(Value::Nil);
            }
            if !(0..=MAX_BULK_BYTES).contains(&len) {
                return protocol(format!("bulk length {len} is out of range"));
            }
            let len = len as usize;
            // Grow with what arrives; never allocate the declared length up front.
            let mut data = Vec::with_capacity(len.min(64 * 1024));
            reader.by_ref().take(len as u64).read_to_end(&mut data)?;
            let mut terminator = [0u8; 2];
            if data.len() == len {
                reader.read_exact(&mut terminator)?;
            } else {
                return Err(DecodeError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the connection was closed in the middle of a reply",
                )));
            }
            if &terminator != b"\r\n" {
                return protocol("a bulk string is not followed by CR LF");
            }
            Ok(Value::Bulk(data))
        }
        b'*' => {
            let len = parse_int(rest, "array length")?;
            if len == -1 {
                return Ok(Value::Nil);
            }
            if !(0..=MAX_ARRAY_ELEMENTS).contains(&len) {
                return protocol(format!("array length {len} is out of range"));
            }
            if depth >= MAX_DEPTH {
                return protocol(format!("arrays are nested deeper than {MAX_DEPTH} levels"));
            }
            let mut items = Vec::with_capacity((len as usize).min(1024));
            for _ in 0..len {
                items.push(read_nested(reader, depth + 1)?);
            }
            Ok(Value::Array(items))
        }
        other => protocol(format!(
            "unexpected reply type byte {:?} (is this a DiskDB or Redis port?)",
            other as char
        )),
    }
}

/// Decode one reply from the start of `buf`.
///
/// Returns the value and the number of bytes it took, or `None` when `buf`
/// holds only the beginning of a reply and more bytes are needed.
pub fn parse(buf: &[u8]) -> Result<Option<(Value, usize)>, DecodeError> {
    let mut cursor = io::Cursor::new(buf);
    match read_value(&mut cursor) {
        Ok(value) => Ok(Some((value, cursor.position() as usize))),
        Err(DecodeError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(bytes: &[u8]) -> Value {
        let (value, used) = parse(bytes).unwrap().expect("a complete reply");
        assert_eq!(used, bytes.len());
        value
    }

    fn bulk(text: &str) -> Value {
        Value::Bulk(text.as_bytes().to_vec())
    }

    #[test]
    fn encodes_a_command_as_an_array_of_bulk_strings() {
        let mut out = Vec::new();
        encode_command(&["SET", "greeting", "hello world"], &mut out);
        assert_eq!(
            out,
            b"*3\r\n$3\r\nSET\r\n$8\r\ngreeting\r\n$11\r\nhello world\r\n"
        );
        out.clear();
        encode_command(&[&b"ECHO"[..], &b"\x00\r\n\xff"[..], &b""[..]], &mut out);
        assert_eq!(out, b"*3\r\n$4\r\nECHO\r\n$4\r\n\x00\r\n\xff\r\n$0\r\n\r\n");
    }

    #[test]
    fn decodes_every_type() {
        assert_eq!(one(b"+OK\r\n"), Value::Simple("OK".into()));
        assert_eq!(one(b"+\r\n"), Value::Simple(String::new()));
        assert_eq!(one(b"-ERR no\r\n"), Value::Error("ERR no".into()));
        assert_eq!(one(b":42\r\n"), Value::Integer(42));
        assert_eq!(one(b":-2\r\n"), Value::Integer(-2));
        assert_eq!(one(b":-9223372036854775808\r\n"), Value::Integer(i64::MIN));
        assert_eq!(one(b"$5\r\nhello\r\n"), bulk("hello"));
        assert_eq!(one(b"$0\r\n\r\n"), bulk(""));
        assert_eq!(one(b"$-1\r\n"), Value::Nil);
        assert_eq!(one(b"*-1\r\n"), Value::Nil);
        assert_eq!(one(b"*0\r\n"), Value::Array(vec![]));
        assert_eq!(
            one(b"$6\r\na\r\nb\x00\xff\r\n"),
            Value::Bulk(b"a\r\nb\x00\xff".to_vec())
        );
    }

    #[test]
    fn decodes_nested_arrays() {
        let reply = b"*3\r\n$1\r\n0\r\n*2\r\n$1\r\na\r\n*1\r\n:7\r\n$-1\r\n";
        assert_eq!(
            one(reply),
            Value::Array(vec![
                bulk("0"),
                Value::Array(vec![bulk("a"), Value::Array(vec![Value::Integer(7)])]),
                Value::Nil,
            ])
        );
    }

    #[test]
    fn stops_at_the_end_of_one_reply() {
        let (value, used) = parse(b":1\r\n:2\r\n").unwrap().unwrap();
        assert_eq!((value, used), (Value::Integer(1), 4));
    }

    #[test]
    fn every_proper_prefix_of_a_reply_is_incomplete() {
        let reply: &[u8] = b"*4\r\n$5\r\nhello\r\n:12\r\n*2\r\n+OK\r\n-ERR x\r\n$-1\r\n";
        for cut in 0..reply.len() {
            assert!(
                parse(&reply[..cut]).unwrap().is_none(),
                "a prefix of {cut} bytes should be incomplete"
            );
        }
        assert!(parse(reply).unwrap().is_some());
    }

    /// A reader that hands out one byte per call, as a slow network would.
    struct Trickle<'a>(&'a [u8]);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.split_first() {
                Some((first, rest)) if !buf.is_empty() => {
                    buf[0] = *first;
                    self.0 = rest;
                    Ok(1)
                }
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn reads_a_reply_that_arrives_one_byte_at_a_time() {
        let reply: &[u8] = b"*2\r\n$12\r\nhello\r\nworld\r\n*1\r\n:-5\r\n";
        let mut reader = io::BufReader::with_capacity(1, Trickle(reply));
        assert_eq!(
            read_value(&mut reader).unwrap(),
            Value::Array(vec![
                Value::Bulk(b"hello\r\nworld".to_vec()),
                Value::Array(vec![Value::Integer(-5)])
            ])
        );
    }

    fn is_protocol_error(bytes: &[u8]) -> bool {
        matches!(parse(bytes), Err(DecodeError::Protocol(_)))
    }

    #[test]
    fn rejects_bad_lengths() {
        assert!(is_protocol_error(b"$-2\r\n"));
        assert!(is_protocol_error(b"*-2\r\n"));
        assert!(is_protocol_error(b"$abc\r\n"));
        assert!(is_protocol_error(b"$\r\n"));
        assert!(is_protocol_error(b"$+5\r\nhello\r\n"));
        assert!(is_protocol_error(b"$ 5\r\nhello\r\n"));
        assert!(is_protocol_error(b"$99999999999999999999999\r\n"));
        assert!(is_protocol_error(b"*99999999999999999999999\r\n"));
        assert!(is_protocol_error(b"$9223372036854775807\r\n"));
        assert!(is_protocol_error(b"*9223372036854775807\r\n"));
        assert!(is_protocol_error(b":12x\r\n"));
        assert!(is_protocol_error(b":\r\n"));
    }

    #[test]
    fn a_huge_declared_length_allocates_nothing_until_bytes_arrive() {
        // 512 MiB declared, 3 bytes sent: incomplete, and no 512 MiB buffer.
        assert!(parse(b"$536870912\r\nabc").unwrap().is_none());
        // A large array of which nothing has arrived.
        assert!(parse(b"*67108864\r\n").unwrap().is_none());
    }

    #[test]
    fn rejects_garbage() {
        assert!(is_protocol_error(b"PONG\r\n"));
        assert!(is_protocol_error(b"\r\n"));
        assert!(is_protocol_error(b"+OK\n"));
        assert!(is_protocol_error(b"$3\r\nabcXY"));
        assert!(is_protocol_error(b"HTTP/1.1 400 Bad Request\r\n\r\n"));
        assert!(is_protocol_error(b"%1\r\n+a\r\n+b\r\n"));
    }

    #[test]
    fn rejects_arrays_nested_too_deep() {
        let mut deep = Vec::new();
        for _ in 0..(MAX_DEPTH + 5) {
            deep.extend_from_slice(b"*1\r\n");
        }
        deep.extend_from_slice(b":1\r\n");
        assert!(is_protocol_error(&deep));

        let mut fine = Vec::new();
        for _ in 0..MAX_DEPTH {
            fine.extend_from_slice(b"*1\r\n");
        }
        fine.extend_from_slice(b":1\r\n");
        assert!(parse(&fine).unwrap().is_some());
    }

    #[test]
    fn rejects_a_line_without_end() {
        let mut long = vec![b'+'];
        long.resize(MAX_LINE_BYTES + 10, b'a');
        assert!(is_protocol_error(&long));
    }

    #[test]
    fn invalid_utf8_in_a_status_line_is_replaced_not_fatal() {
        assert_eq!(one(b"+a\xffb\r\n"), Value::Simple("a\u{fffd}b".into()));
    }

    /// A small deterministic generator (xorshift), so the test needs no crate.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn random_value(rng: &mut Rng, depth: usize) -> Value {
        let kinds = if depth >= 4 { 5 } else { 6 };
        match rng.below(kinds) {
            0 => Value::Simple(format!("S{}", rng.below(1000))),
            1 => Value::Error(format!("ERR {}", rng.below(1000))),
            2 => Value::Integer(rng.next() as i64),
            3 => {
                let len = rng.below(40) as usize;
                Value::Bulk((0..len).map(|_| rng.below(256) as u8).collect())
            }
            4 => Value::Nil,
            _ => {
                let len = rng.below(5) as usize;
                Value::Array((0..len).map(|_| random_value(rng, depth + 1)).collect())
            }
        }
    }

    fn encode_value(value: &Value, out: &mut Vec<u8>) {
        match value {
            Value::Simple(s) => out.extend_from_slice(format!("+{s}\r\n").as_bytes()),
            Value::Error(s) => out.extend_from_slice(format!("-{s}\r\n").as_bytes()),
            Value::Integer(i) => out.extend_from_slice(format!(":{i}\r\n").as_bytes()),
            Value::Bulk(b) => {
                out.extend_from_slice(format!("${}\r\n", b.len()).as_bytes());
                out.extend_from_slice(b);
                out.extend_from_slice(b"\r\n");
            }
            Value::Nil => out.extend_from_slice(b"$-1\r\n"),
            Value::Array(items) => {
                out.extend_from_slice(format!("*{}\r\n", items.len()).as_bytes());
                items.iter().for_each(|item| encode_value(item, out));
            }
        }
    }

    #[test]
    fn random_values_survive_a_round_trip() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..2000 {
            let value = random_value(&mut rng, 0);
            let mut wire = Vec::new();
            encode_value(&value, &mut wire);
            assert_eq!(one(&wire), value);
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng(0xDEAD_BEEF_CAFE_F00D);
        let alphabet: &[u8] = b"+-:$*\r\n0123456789-1 abc\x00\xff";
        for round in 0..20_000 {
            let len = rng.below(48) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    if round % 2 == 0 {
                        alphabet[rng.below(alphabet.len() as u64) as usize]
                    } else {
                        rng.below(256) as u8
                    }
                })
                .collect();
            // Any outcome is fine as long as it is a return value.
            if let Ok(Some((_, used))) = parse(&bytes) {
                assert!(used <= bytes.len());
            }
        }
    }

    #[test]
    fn corrupted_valid_replies_never_panic() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for _ in 0..5000 {
            let value = random_value(&mut rng, 0);
            let mut wire = Vec::new();
            encode_value(&value, &mut wire);
            for _ in 0..=rng.below(3) {
                if wire.is_empty() {
                    break;
                }
                let at = rng.below(wire.len() as u64) as usize;
                match rng.below(3) {
                    0 => wire[at] = rng.below(256) as u8,
                    1 => {
                        wire.remove(at);
                    }
                    _ => wire.truncate(at),
                }
            }
            let _ = parse(&wire);
        }
    }
}
