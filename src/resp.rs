//! The Redis wire protocol, version 2 (RESP2).
//!
//! A request whose first byte is `*` is an array of bulk strings:
//! `*<n>\r\n` followed by `n` times `$<len>\r\n<bytes>\r\n`. It is decoded by
//! [`Decoder`] and answered with [`encode_response`]. Every other request is
//! a line-protocol request and never reaches this module.
//!
//! The decoder is a state machine that is fed whatever bytes have arrived.
//! It never allocates for a length a client merely declared: memory grows
//! only with bytes that were actually received, and a request that declares
//! more than the limits allow is rejected when its header is read.

use crate::protocol::{Request, Response};
use bytes::BufMut;
use std::future::Future;
use std::pin::Pin;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// Longest accepted `*<n>` or `$<len>` header, in bytes, not counting CRLF.
const MAX_HEADER_BYTES: usize = 32;

/// Size limits for one RESP request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Most arguments in one request, counting the command name.
    pub(crate) max_args: usize,
    /// Most bytes in one request, counting headers and terminators.
    pub(crate) max_bytes: usize,
    /// The limits are the reduced ones of a connection that has not
    /// authenticated. Only changes the error text.
    pub(crate) unauthenticated: bool,
}

/// What the decoder knows after consuming some input.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    /// The request is incomplete: feed more bytes.
    NeedMore,
    /// A complete request. Take its arguments with [`Decoder::take_args`].
    Request,
    /// A complete request with no arguments (`*0` or `*-1`), which is
    /// ignored without a reply, as Redis does.
    Empty,
    /// The stream is not valid RESP and cannot be resynchronised.
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    ArrayHeader,
    BulkHeader,
    BulkBody,
    BulkCr,
    BulkLf,
}

/// Incremental decoder for one RESP request at a time.
#[derive(Debug)]
pub(crate) struct Decoder {
    state: State,
    /// Bytes of the header line being read, without its terminator.
    header: Vec<u8>,
    args: Vec<Vec<u8>>,
    current: Vec<u8>,
    /// Arguments still to come, including the one being read.
    remaining_args: usize,
    /// Bytes of the current bulk string still to come.
    remaining_body: usize,
    /// Bytes of this request consumed so far, plus the declared length of
    /// the bulk string being read.
    total: usize,
    /// False for a scan that only looks for the end of the request.
    store: bool,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Self::with_store(true)
    }

    fn with_store(store: bool) -> Self {
        Self {
            state: State::ArrayHeader,
            header: Vec::new(),
            args: Vec::new(),
            current: Vec::new(),
            remaining_args: 0,
            remaining_body: 0,
            total: 0,
            store,
        }
    }

    /// Forget a partly decoded request.
    pub(crate) fn reset(&mut self) {
        self.state = State::ArrayHeader;
        self.header.clear();
        self.args.clear();
        self.current.clear();
        self.remaining_args = 0;
        self.remaining_body = 0;
        self.total = 0;
    }

    /// The arguments of the request that [`Status::Request`] reported.
    pub(crate) fn take_args(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.args)
    }

    /// Consume bytes from `input` until the request is complete, the input
    /// runs out or the stream is found to be malformed. Returns how many
    /// bytes were consumed. After anything but `NeedMore` the decoder is
    /// ready for the next request (once `take_args` has been called).
    pub(crate) fn feed(&mut self, input: &[u8], limits: &Limits) -> (usize, Status) {
        let mut pos = 0;
        while pos < input.len() {
            match self.state {
                State::ArrayHeader | State::BulkHeader => {
                    let byte = input[pos];
                    pos += 1;
                    self.total += 1;
                    if byte != b'\n' {
                        if self.header.len() >= MAX_HEADER_BYTES + 1 {
                            return self.fail(pos, "length header is too long".to_string());
                        }
                        self.header.push(byte);
                        continue;
                    }
                    if self.header.pop() != Some(b'\r') {
                        return self.fail(pos, "length header is not terminated by CRLF".to_string());
                    }
                    let result = if self.state == State::ArrayHeader {
                        self.array_header(limits)
                    } else {
                        self.bulk_header(limits)
                    };
                    self.header.clear();
                    match result {
                        Ok(None) => {}
                        Ok(Some(status)) => {
                            self.reset();
                            return (pos, status);
                        }
                        Err(message) => return self.fail(pos, message),
                    }
                }
                State::BulkBody => {
                    let take = self.remaining_body.min(input.len() - pos);
                    if self.store {
                        if self.current.is_empty() && take == self.remaining_body {
                            // The whole string has arrived: one exact allocation.
                            self.current = input[pos..pos + take].to_vec();
                        } else {
                            self.current.extend_from_slice(&input[pos..pos + take]);
                        }
                    }
                    pos += take;
                    self.remaining_body -= take;
                    if self.remaining_body == 0 {
                        self.state = State::BulkCr;
                    }
                }
                State::BulkCr => {
                    if input[pos] != b'\r' {
                        return self.fail(pos, "bulk string is not terminated by CRLF".to_string());
                    }
                    pos += 1;
                    self.state = State::BulkLf;
                }
                State::BulkLf => {
                    if input[pos] != b'\n' {
                        return self.fail(pos, "bulk string is not terminated by CRLF".to_string());
                    }
                    pos += 1;
                    if self.store {
                        self.args.push(std::mem::take(&mut self.current));
                    }
                    self.remaining_args -= 1;
                    if self.remaining_args == 0 {
                        // Keep `args` for `take_args`.
                        self.state = State::ArrayHeader;
                        self.total = 0;
                        return (pos, Status::Request);
                    }
                    self.state = State::BulkHeader;
                }
            }
        }
        (pos, Status::NeedMore)
    }

    fn fail(&mut self, consumed: usize, message: String) -> (usize, Status) {
        self.reset();
        (consumed, Status::Error(message))
    }

    /// Handle a complete `*<n>` line. `Ok(Some(_))` ends the request.
    fn array_header(&mut self, limits: &Limits) -> Result<Option<Status>, String> {
        let digits = match self.header.split_first() {
            Some((b'*', digits)) => digits,
            _ => return Err("expected '*'".to_string()),
        };
        let count = parse_length(digits).ok_or_else(|| "invalid multibulk length".to_string())?;
        if count == 0 || count == -1 {
            return Ok(Some(Status::Empty));
        }
        if count < 0 {
            return Err("invalid multibulk length".to_string());
        }
        if count as u64 > limits.max_args as u64 {
            return Err(if limits.unauthenticated {
                "unauthenticated multibulk length".to_string()
            } else {
                format!("request has more than {} arguments", limits.max_args)
            });
        }
        // Every argument takes at least "$0\r\n\r\n".
        self.check_size((count as usize).saturating_mul(6), limits)?;
        self.remaining_args = count as usize;
        self.state = State::BulkHeader;
        Ok(None)
    }

    /// Handle a complete `$<len>` line.
    fn bulk_header(&mut self, limits: &Limits) -> Result<Option<Status>, String> {
        let digits = match self.header.split_first() {
            Some((b'$', digits)) => digits,
            Some((b'*', _)) => return Err("nested arrays are not allowed in a request".to_string()),
            Some((other, _)) => {
                return Err(format!("expected '$', got '{}'", other.escape_ascii()));
            }
            None => return Err("expected '$', got an empty line".to_string()),
        };
        let len = parse_length(digits).filter(|len| *len >= 0).ok_or_else(|| "invalid bulk length".to_string())?;
        let len = usize::try_from(len).map_err(|_| "invalid bulk length".to_string())?;
        // The string, its CRLF, and the least the remaining arguments take.
        let rest = (self.remaining_args - 1).saturating_mul(6);
        self.check_size(len.saturating_add(2).saturating_add(rest), limits)?;
        self.total += len + 2;
        self.remaining_body = len;
        self.state = if len == 0 { State::BulkCr } else { State::BulkBody };
        Ok(None)
    }

    /// Fail if the request cannot fit in the limit, given that at least
    /// `more` further bytes belong to it.
    fn check_size(&self, more: usize, limits: &Limits) -> Result<(), String> {
        if self.total.saturating_add(more) <= limits.max_bytes {
            return Ok(());
        }
        Err(if limits.unauthenticated {
            "unauthenticated bulk length".to_string()
        } else {
            format!("request exceeds {} bytes", limits.max_bytes)
        })
    }
}

/// Parse a RESP length: decimal digits with an optional leading `-`.
fn parse_length(digits: &[u8]) -> Option<i64> {
    let (negative, digits) = match digits.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, digits),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(if negative { -value } else { value })
}

/// Whether `buffered` starts with a request that can be decoded without
/// waiting for more input: a complete line, a complete RESP request, or a
/// RESP request that is already known to be malformed or over the limits.
pub(crate) fn request_buffered(buffered: &[u8], limits: &Limits) -> bool {
    match buffered.first() {
        None => false,
        Some(b'*') => Decoder::with_store(false).feed(buffered, limits).1 != Status::NeedMore,
        Some(_) => buffered.contains(&b'\n'),
    }
}

/// How a reply is encoded when the command, not the `Response` alone,
/// decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyShape {
    /// The mapping described on [`encode_response`].
    Plain,
    /// A string reply is a simple string (`+PONG`), as Redis sends for
    /// `PING` and `TYPE`.
    SimpleString,
    /// A missing value is the null array `*-1` and not the null bulk
    /// string, as Redis sends for `LPOP key count` and `RPOP key count` on
    /// a key that does not exist: the reply to those is an array when
    /// there is one.
    NilArray,
}

impl ReplyShape {
    pub(crate) fn of(request: &crate::error::Result<Request>) -> Self {
        match request {
            Ok(request) => ReplyShape::of_request(request),
            Err(_) => ReplyShape::Plain,
        }
    }

    pub(crate) fn of_request(request: &Request) -> Self {
        match request {
            Request::Ping | Request::Type { .. } => ReplyShape::SimpleString,
            Request::LPop { count: Some(_), .. } | Request::RPop { count: Some(_), .. } => ReplyShape::NilArray,
            _ => ReplyShape::Plain,
        }
    }
}

/// The shape of the reply to one request of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplyShapes {
    /// One reply.
    One(ReplyShape),
    /// The reply of `EXEC`: an array with the reply of each command of the
    /// transaction, each in the shape it has outside one.
    Each(Vec<ReplyShape>),
}

/// Append the RESP2 encoding of `response`, the reply to a request whose
/// reply has the shape `shapes`.
pub(crate) fn encode_reply<B: BufMut>(response: &Response, shapes: &ReplyShapes, out: &mut B) {
    match (shapes, response) {
        (ReplyShapes::One(shape), response) => encode_response(response, *shape, out),
        (ReplyShapes::Each(shapes), Response::Array(items)) => {
            out.put_u8(b'*');
            out.put_slice(items.len().to_string().as_bytes());
            out.put_slice(b"\r\n");
            for (index, item) in items.iter().enumerate() {
                encode_response(item, shapes.get(index).copied().unwrap_or(ReplyShape::Plain), out);
            }
        }
        (ReplyShapes::Each(_), response) => encode_response(response, ReplyShape::Plain, out),
    }
}

/// Error codes that a message may already start with. Anything else is
/// sent as `-ERR <message>`.
const ERROR_CODES: [&str; 6] = ["ERR", "WRONGTYPE", "NOAUTH", "WRONGPASS", "NOPROTO", "EXECABORT"];

/// Append the RESP2 encoding of `response` to `out`.
///
/// `Ok` is `+OK`, a string is a bulk string, a missing value is the null
/// bulk string `$-1`, an integer is `:n`, an array is `*n` followed by its
/// elements, and an error is `-<CODE> message` on one line.
pub(crate) fn encode_response<B: BufMut>(response: &Response, shape: ReplyShape, out: &mut B) {
    match response {
        Response::Ok => out.put_slice(b"+OK\r\n"),
        Response::String(Some(value)) => {
            if shape == ReplyShape::SimpleString && !value.contains(['\r', '\n']) {
                out.put_u8(b'+');
                out.put_slice(value.as_bytes());
                out.put_slice(b"\r\n");
            } else {
                encode_bulk(value.as_bytes(), out);
            }
        }
        Response::String(None) | Response::Null if shape == ReplyShape::NilArray => out.put_slice(b"*-1\r\n"),
        Response::String(None) | Response::Null => out.put_slice(b"$-1\r\n"),
        Response::Integer(value) => {
            out.put_u8(b':');
            out.put_slice(value.to_string().as_bytes());
            out.put_slice(b"\r\n");
        }
        Response::Array(items) => {
            out.put_u8(b'*');
            out.put_slice(items.len().to_string().as_bytes());
            out.put_slice(b"\r\n");
            for item in items {
                encode_response(item, ReplyShape::Plain, out);
            }
        }
        Response::Error(message) => encode_error(message, out),
    }
}

fn encode_bulk<B: BufMut>(value: &[u8], out: &mut B) {
    out.put_u8(b'$');
    out.put_slice(value.len().to_string().as_bytes());
    out.put_slice(b"\r\n");
    out.put_slice(value);
    out.put_slice(b"\r\n");
}

/// Append `-<CODE> message\r\n`. The message keeps its own leading code if
/// it has one, and line breaks in it are replaced by spaces.
pub(crate) fn encode_error<B: BufMut>(message: &str, out: &mut B) {
    let has_code = ERROR_CODES.iter().any(|code| {
        message.strip_prefix(code).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    });
    out.put_u8(b'-');
    if !has_code {
        out.put_slice(b"ERR ");
    }
    for byte in message.bytes() {
        out.put_u8(if byte == b'\r' || byte == b'\n' { b' ' } else { byte });
    }
    out.put_slice(b"\r\n");
}

/// Append `args` as a RESP request.
pub(crate) fn encode_request(args: &[String], out: &mut Vec<u8>) {
    out.push(b'*');
    out.extend_from_slice(args.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    for arg in args {
        encode_bulk(arg.as_bytes(), out);
    }
}

/// Deepest array nesting [`read_reply`] follows.
const MAX_REPLY_DEPTH: usize = 32;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_string())
}

/// Read one RESP2 reply, for clients.
///
/// `+OK` becomes `Response::Ok` and any other simple string a string; the
/// null bulk string and the null array become `Response::Null`; an error
/// keeps its text, without a leading `ERR `.
pub(crate) async fn read_reply<R>(reader: &mut R) -> std::io::Result<Response>
where
    R: AsyncBufRead + Unpin + Send,
{
    read_reply_at(reader, 0).await
}

fn read_reply_at<'a, R>(
    reader: &'a mut R,
    depth: usize,
) -> Pin<Box<dyn Future<Output = std::io::Result<Response>> + Send + 'a>>
where
    R: AsyncBufRead + Unpin + Send,
{
    Box::pin(async move {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if !line.ends_with(b"\r\n") || line.len() < 3 {
            return Err(invalid("reply line is not terminated by CRLF"));
        }
        line.truncate(line.len() - 2);
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).map_err(|_| invalid("reply is not valid UTF-8"));
        let body = &line[1..];
        match line[0] {
            b'+' if body == b"OK" => Ok(Response::Ok),
            b'+' => Ok(Response::String(Some(text(body)?))),
            b'-' => {
                let message = text(body)?;
                Ok(Response::Error(message.strip_prefix("ERR ").map(str::to_string).unwrap_or(message)))
            }
            b':' => text(body)?.parse().map(Response::Integer).map_err(|_| invalid("invalid integer reply")),
            b'$' => match parse_length(body) {
                Some(-1) => Ok(Response::Null),
                Some(len) if len >= 0 => {
                    let mut value = Vec::new();
                    // Grows with the bytes received, not with the declared length.
                    let read = (&mut *reader).take(len as u64 + 2).read_to_end(&mut value).await?;
                    if read as u64 != len as u64 + 2 {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    if !value.ends_with(b"\r\n") {
                        return Err(invalid("bulk reply is not terminated by CRLF"));
                    }
                    value.truncate(value.len() - 2);
                    String::from_utf8(value)
                        .map(|value| Response::String(Some(value)))
                        .map_err(|_| invalid("reply is not valid UTF-8"))
                }
                _ => Err(invalid("invalid bulk length in reply")),
            },
            b'*' => match parse_length(body) {
                Some(-1) => Ok(Response::Null),
                Some(count) if count >= 0 => {
                    if depth >= MAX_REPLY_DEPTH {
                        return Err(invalid("reply is nested too deeply"));
                    }
                    let mut items = Vec::new();
                    for _ in 0..count {
                        items.push(read_reply_at(reader, depth + 1).await?);
                    }
                    Ok(Response::Array(items))
                }
                _ => Err(invalid("invalid array length in reply")),
            },
            _ => Err(invalid("unknown reply type")),
        }
    })
}

/// Deterministic pseudo-random input for the serve-loop tests: a mix of
/// RESP fragments, line-protocol fragments and arbitrary bytes.
#[cfg(test)]
pub(crate) fn fuzz_input(seed: u64, pieces: usize) -> Vec<u8> {
    const FRAGMENTS: [&[u8]; 24] = [
        b"*", b"$", b"\r\n", b"\n", b"\r", b"*1\r\n", b"*2\r\n", b"*3\r\n", b"$3\r\n", b"$0\r\n", b"$-1\r\n",
        b"*-1\r\n", b"*0\r\n", b"SET", b"GET", b"PING", b"AUTH", b"HELLO", b"QUIT", b" ", b"key", b"0", b"9", b"-",
    ];
    // xorshift64*
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    };
    let mut out = Vec::new();
    for _ in 0..pieces {
        match next() % 4 {
            0 => out.push(next() as u8),
            1 => out.extend_from_slice(next().to_string().as_bytes()),
            _ => out.extend_from_slice(FRAGMENTS[(next() % FRAGMENTS.len() as u64) as usize]),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits { max_args: 16, max_bytes: 4096, unauthenticated: false };

    /// Decode every request in `input`, feeding `chunk` bytes at a time.
    fn decode_all(input: &[u8], chunk: usize, limits: &Limits) -> Vec<Result<Vec<Vec<u8>>, String>> {
        let mut decoder = Decoder::new();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < input.len() {
            let end = (pos + chunk).min(input.len());
            let (used, status) = decoder.feed(&input[pos..end], limits);
            pos += used;
            match status {
                Status::NeedMore => assert_eq!(pos, end, "NeedMore must consume everything"),
                Status::Request => out.push(Ok(decoder.take_args())),
                Status::Empty => out.push(Ok(Vec::new())),
                Status::Error(message) => {
                    out.push(Err(message));
                    return out;
                }
            }
        }
        out
    }

    fn args(items: &[&[u8]]) -> Result<Vec<Vec<u8>>, String> {
        Ok(items.iter().map(|item| item.to_vec()).collect())
    }

    #[test]
    fn decodes_requests_whatever_the_chunking() {
        let input = b"*3\r\n$3\r\nSET\r\n$3\r\nk y\r\n$6\r\na\r\nb\n \r\n*1\r\n$4\r\nPING\r\n*2\r\n$4\r\nECHO\r\n$0\r\n\r\n";
        for chunk in [1, 2, 3, 5, 7, 1000] {
            let decoded = decode_all(input, chunk, &LIMITS);
            assert_eq!(
                decoded,
                vec![args(&[b"SET", b"k y", b"a\r\nb\n "]), args(&[b"PING"]), args(&[b"ECHO", b""])],
                "chunk size {}",
                chunk
            );
        }
    }

    #[test]
    fn arguments_are_binary_safe() {
        let all: Vec<u8> = (0..=255).collect();
        let mut input = b"*2\r\n$1\r\nX\r\n$256\r\n".to_vec();
        input.extend_from_slice(&all);
        input.extend_from_slice(b"\r\n");
        assert_eq!(decode_all(&input, 3, &LIMITS), vec![args(&[b"X", &all])]);
    }

    #[test]
    fn empty_and_null_arrays_are_empty_requests() {
        assert_eq!(decode_all(b"*0\r\n*-1\r\n*1\r\n$1\r\nA\r\n", 1, &LIMITS), vec![args(&[]), args(&[]), args(&[b"A"])]);
    }

    fn error_of(input: &[u8]) -> String {
        for chunk in [1, 1000] {
            let decoded = decode_all(input, chunk, &LIMITS);
            assert!(matches!(decoded.last(), Some(Err(_))), "{:?} decoded to {:?}", String::from_utf8_lossy(input), decoded);
        }
        decode_all(input, 1000, &LIMITS).pop().unwrap().unwrap_err()
    }

    #[test]
    fn malformed_frames_are_errors() {
        assert_eq!(error_of(b"*x\r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*\r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*+1\r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*1 \r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*-2\r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*99999999999999999999\r\n"), "invalid multibulk length");
        assert_eq!(error_of(b"*1\n$1\r\nA\r\n"), "length header is not terminated by CRLF");
        assert_eq!(error_of(b"*1\r\n$1\nA\r\n"), "length header is not terminated by CRLF");
        assert_eq!(error_of(b"*1\r\n:1\r\n"), "expected '$', got ':'");
        assert_eq!(error_of(b"*1\r\n+OK\r\n"), "expected '$', got '+'");
        assert_eq!(error_of(b"*1\r\n\r\n"), "expected '$', got an empty line");
        assert_eq!(error_of(b"*1\r\n\x00\r\n"), "expected '$', got '\\x00'");
        assert_eq!(error_of(b"*1\r\n*1\r\n$1\r\nA\r\n"), "nested arrays are not allowed in a request");
        assert_eq!(error_of(b"*1\r\n$-1\r\n"), "invalid bulk length");
        assert_eq!(error_of(b"*1\r\n$abc\r\n"), "invalid bulk length");
        assert_eq!(error_of(b"*1\r\n$\r\n"), "invalid bulk length");
        assert_eq!(error_of(b"*1\r\n$3\r\nabcde\r\n"), "bulk string is not terminated by CRLF");
        assert_eq!(error_of(b"*1\r\n$3\r\nabc\rX"), "bulk string is not terminated by CRLF");
        assert_eq!(error_of(b"*1\r\n$3\r\nabc\n\n"), "bulk string is not terminated by CRLF");
        assert_eq!(error_of(&[b"*".as_slice(), &[b'1'; 100], b"\r\n"].concat()), "length header is too long");
        assert_eq!(error_of(&[b"*1\r\n$".as_slice(), &[b'1'; 100]].concat()), "length header is too long");
    }

    #[test]
    fn the_decoder_is_reusable_after_an_error() {
        let mut decoder = Decoder::new();
        assert!(matches!(decoder.feed(b"*2\r\n$1\r\nA\r\n:", &LIMITS).1, Status::NeedMore));
        assert!(matches!(decoder.feed(b"1\r\n", &LIMITS).1, Status::Error(_)));
        assert_eq!(decoder.feed(b"*1\r\n$1\r\nB\r\n", &LIMITS), (11, Status::Request));
        assert_eq!(decoder.take_args(), vec![b"B".to_vec()]);
    }

    #[test]
    fn argument_count_is_capped_when_the_header_is_read() {
        assert_eq!(decode_all(b"*16\r\n", 1000, &LIMITS), vec![]);
        assert_eq!(error_of(b"*17\r\n"), "request has more than 16 arguments");
        let pre_auth = Limits { max_args: 2, max_bytes: 64, unauthenticated: true };
        assert_eq!(decode_all(b"*3\r\n", 1000, &pre_auth), vec![Err("unauthenticated multibulk length".to_string())]);
    }

    #[test]
    fn request_size_is_capped_when_a_length_is_declared() {
        // Exactly at the limit: "*1\r\n" + "$N\r\n" + N + "\r\n".
        let limits = Limits { max_args: 16, max_bytes: 4 + 6 + 100 + 2, unauthenticated: false };
        let mut fits = b"*1\r\n$100\r\n".to_vec();
        fits.extend_from_slice(&[b'x'; 100]);
        fits.extend_from_slice(b"\r\n");
        assert_eq!(fits.len(), limits.max_bytes);
        assert_eq!(decode_all(&fits, 7, &limits), vec![Ok(vec![vec![b'x'; 100]])]);

        // One byte more is refused from the header alone, with no payload.
        assert_eq!(decode_all(b"*1\r\n$101\r\n", 1000, &limits), vec![Err("request exceeds 112 bytes".to_string())]);
        // So is a length no machine could hold.
        assert_eq!(
            decode_all(b"*1\r\n$9223372036854775807\r\n", 1000, &limits),
            vec![Err("request exceeds 112 bytes".to_string())]
        );
        // The arguments still to come count as well.
        let small = Limits { max_args: 16, max_bytes: 40, unauthenticated: false };
        assert_eq!(decode_all(b"*7\r\n", 1000, &small), vec![Err("request exceeds 40 bytes".to_string())]);
        // Several strings that each fit, but not together.
        assert_eq!(
            decode_all(b"*2\r\n$50\r\n", 1000, &limits).len(),
            0,
            "the first string fits"
        );
        let mut two = b"*2\r\n$60\r\n".to_vec();
        two.extend_from_slice(&[b'x'; 60]);
        two.extend_from_slice(b"\r\n$60\r\n");
        assert_eq!(decode_all(&two, 1000, &limits), vec![Err("request exceeds 112 bytes".to_string())]);

        let pre_auth = Limits { max_args: 16, max_bytes: 64, unauthenticated: true };
        assert_eq!(decode_all(b"*1\r\n$100\r\n", 1000, &pre_auth), vec![Err("unauthenticated bulk length".to_string())]);
    }

    #[test]
    fn a_declared_length_allocates_nothing() {
        let limits = Limits { max_args: 16, max_bytes: 1 << 40, unauthenticated: false };
        let mut decoder = Decoder::new();
        assert_eq!(decoder.feed(b"*1\r\n$1000000000\r\nabc", &limits), (20, Status::NeedMore));
        assert!(decoder.current.capacity() < 1024, "allocated {} bytes for 3 received", decoder.current.capacity());
    }

    #[test]
    fn request_buffered_matches_the_decoder() {
        let buffered = |bytes: &[u8]| request_buffered(bytes, &LIMITS);
        assert!(!buffered(b""));
        // Lines.
        assert!(!buffered(b"GET k"));
        assert!(buffered(b"GET k\n"));
        assert!(buffered(b"\r\n"));
        // RESP: complete only with the last CRLF.
        let request = b"*2\r\n$3\r\nGET\r\n$3\r\na\nb\r\n";
        for len in 1..request.len() {
            assert!(!buffered(&request[..len]), "{} bytes", len);
        }
        assert!(buffered(request));
        assert!(buffered(&[request.as_slice(), b"*1\r\n$4\r\nPI"].concat()));
        // Empty and malformed requests do not need more input either.
        assert!(buffered(b"*0\r\n"));
        assert!(buffered(b"*x\r\n"));
        assert!(!buffered(b"*1\r\n:"));
        assert!(buffered(b"*1\r\n:1\r\n"));
        assert!(buffered(b"*17\r\n"));
        assert!(buffered(b"*1\r\n$5000\r\n"));
    }

    fn encoded(response: Response, shape: ReplyShape) -> String {
        let mut out = Vec::new();
        encode_response(&response, shape, &mut out);
        String::from_utf8(out).unwrap()
    }

    fn plain(response: Response) -> String {
        encoded(response, ReplyShape::Plain)
    }

    fn string(value: &str) -> Response {
        Response::String(Some(value.to_string()))
    }

    #[test]
    fn encodes_every_reply_type() {
        assert_eq!(plain(Response::Ok), "+OK\r\n");
        assert_eq!(plain(string("hello")), "$5\r\nhello\r\n");
        assert_eq!(plain(string("")), "$0\r\n\r\n");
        assert_eq!(plain(string("a\r\nb")), "$4\r\na\r\nb\r\n");
        assert_eq!(plain(string("héllo")), "$6\r\nhéllo\r\n");
        // A stored "OK" is still a bulk string.
        assert_eq!(plain(string("OK")), "$2\r\nOK\r\n");
        assert_eq!(plain(Response::String(None)), "$-1\r\n");
        assert_eq!(plain(Response::Null), "$-1\r\n");
        assert_eq!(plain(Response::Integer(42)), ":42\r\n");
        assert_eq!(plain(Response::Integer(-7)), ":-7\r\n");
        assert_eq!(plain(Response::Integer(i64::MIN)), ":-9223372036854775808\r\n");
        assert_eq!(plain(Response::Array(vec![])), "*0\r\n");
        assert_eq!(
            plain(Response::Array(vec![string("a"), Response::Integer(1), Response::Null, Response::Ok])),
            "*4\r\n$1\r\na\r\n:1\r\n$-1\r\n+OK\r\n"
        );
        assert_eq!(
            plain(Response::Array(vec![
                Response::Array(vec![string("id"), Response::Array(vec![string("f"), string("v")])]),
                Response::Array(vec![]),
            ])),
            "*2\r\n*2\r\n$2\r\nid\r\n*2\r\n$1\r\nf\r\n$1\r\nv\r\n*0\r\n"
        );
    }

    #[test]
    fn simple_strings_are_used_only_where_asked_and_safe() {
        assert_eq!(encoded(string("PONG"), ReplyShape::SimpleString), "+PONG\r\n");
        assert_eq!(encoded(string("a\nb"), ReplyShape::SimpleString), "$3\r\na\nb\r\n");
        assert_eq!(encoded(Response::Integer(1), ReplyShape::SimpleString), ":1\r\n");
        assert_eq!(ReplyShape::of(&Ok(Request::Ping)), ReplyShape::SimpleString);
        assert_eq!(ReplyShape::of(&Ok(Request::Type { key: "k".into() })), ReplyShape::SimpleString);
        assert_eq!(ReplyShape::of(&Ok(Request::Get { key: "k".into() })), ReplyShape::Plain);
        assert_eq!(ReplyShape::of(&Ok(Request::Echo { message: "m".into() })), ReplyShape::Plain);
    }

    #[test]
    fn a_pop_with_a_count_answers_a_missing_key_with_a_nil_array() {
        let with_count = Request::LPop { key: "k".into(), count: Some(2) };
        assert_eq!(ReplyShape::of(&Ok(with_count)), ReplyShape::NilArray);
        assert_eq!(ReplyShape::of(&Ok(Request::RPop { key: "k".into(), count: Some(0) })), ReplyShape::NilArray);
        assert_eq!(ReplyShape::of(&Ok(Request::LPop { key: "k".into(), count: None })), ReplyShape::Plain);
        assert_eq!(encoded(Response::Null, ReplyShape::NilArray), "*-1\r\n");
        assert_eq!(encoded(Response::String(None), ReplyShape::NilArray), "*-1\r\n");
        // Only the missing value changes: items and errors are as ever.
        assert_eq!(encoded(Response::Array(vec![string("a")]), ReplyShape::NilArray), "*1\r\n$1\r\na\r\n");
        assert_eq!(encoded(Response::Array(vec![]), ReplyShape::NilArray), "*0\r\n");
        assert_eq!(encoded(Response::Error("WRONGTYPE x".into()), ReplyShape::NilArray), "-WRONGTYPE x\r\n");
    }

    #[test]
    fn errors_keep_their_code_or_get_err() {
        let error = |message: &str| plain(Response::Error(message.to_string()));
        assert_eq!(error("something failed"), "-ERR something failed\r\n");
        assert_eq!(error("ERR already coded"), "-ERR already coded\r\n");
        assert_eq!(error(crate::data_types::WRONGTYPE), "-WRONGTYPE Operation against a key holding the wrong kind of value\r\n");
        assert_eq!(error(crate::auth::NOAUTH), "-NOAUTH Authentication required.\r\n");
        assert_eq!(error(crate::auth::WRONGPASS), "-WRONGPASS invalid username-password pair or user is disabled.\r\n");
        assert_eq!(error("NOPROTO unsupported"), "-NOPROTO unsupported\r\n");
        // Upper-case words that are not codes.
        assert_eq!(error("FLUSHDB not implemented for safety"), "-ERR FLUSHDB not implemented for safety\r\n");
        assert_eq!(error("ERRONEOUS thing"), "-ERR ERRONEOUS thing\r\n");
        assert_eq!(error(""), "-ERR \r\n");
        // Never a line break inside an error.
        assert_eq!(error("line one\r\nline two\n"), "-ERR line one  line two \r\n");
        assert_eq!(error("WRONGTYPE a\nb"), "-WRONGTYPE a b\r\n");
    }

    async fn reply(bytes: &[u8]) -> std::io::Result<Response> {
        let mut reader = tokio::io::BufReader::with_capacity(3, bytes);
        read_reply(&mut reader).await
    }

    #[tokio::test]
    async fn replies_round_trip_through_the_client_reader() {
        let responses = [
            Response::Ok,
            string("hello"),
            string(""),
            string("two\r\nlines"),
            Response::Null,
            Response::Integer(-5),
            Response::Array(vec![]),
            Response::Array(vec![string("a"), Response::Array(vec![Response::Integer(1), Response::Null])]),
        ];
        for response in responses {
            let mut bytes = Vec::new();
            encode_response(&response, ReplyShape::Plain, &mut bytes);
            assert_eq!(reply(&bytes).await.unwrap(), response);
        }
        assert_eq!(reply(b"+PONG\r\n").await.unwrap(), string("PONG"));
        assert_eq!(reply(b"-ERR bad thing\r\n").await.unwrap(), Response::Error("bad thing".to_string()));
        assert_eq!(reply(b"-WRONGTYPE x\r\n").await.unwrap(), Response::Error("WRONGTYPE x".to_string()));
        assert_eq!(reply(b"*-1\r\n").await.unwrap(), Response::Null);
    }

    #[tokio::test]
    async fn the_client_reader_rejects_malformed_replies() {
        for bad in [&b""[..], b"\r\n", b"?what\r\n", b"+OK\n", b":x\r\n", b"$3\r\nab", b"$3\r\nabcXX", b"$-2\r\n", b"*1\r\n"] {
            assert!(reply(bad).await.is_err(), "{:?} was accepted", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn requests_are_encoded_as_arrays_of_bulk_strings() {
        let mut out = Vec::new();
        encode_request(&["SET".to_string(), "k".to_string(), "a b\r\n".to_string()], &mut out);
        assert_eq!(out, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$5\r\na b\r\n\r\n");
        assert_eq!(decode_all(&out, 2, &LIMITS), vec![args(&[b"SET", b"k", b"a b\r\n"])]);
    }
}
