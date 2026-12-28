use crate::auth::{ConnectionAuth, Password};
use crate::commands::CommandExecutor;
use crate::config::{ConnectionLimits, UNAUTHENTICATED_MAX_REQUEST_ARGS, UNAUTHENTICATED_MAX_REQUEST_BYTES};
use crate::error::{DiskDBError, Result};
use crate::protocol::{Request, Response};
use crate::resp;
use crate::session::Session;
use crate::shutdown::ShutdownSignal;
use log::{error, info, warn};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_native_tls::TlsStream;

pub enum Connection {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
    /// A client on the Unix domain socket. Never wrapped in TLS.
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl Connection {
    /// Serve the connection until it ends.
    ///
    /// On a server with a password the connection has
    /// `limits.auth_timeout`, counted from this call, to authenticate. The
    /// servers count from the moment the connection was accepted instead,
    /// which includes a TLS handshake.
    pub async fn handle(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        shutdown: ShutdownSignal,
    ) -> Result<()> {
        let auth_deadline = limits.auth_deadline(password.is_some(), tokio::time::Instant::now());
        self.handle_until(executor, addr, limits, password, shutdown, auth_deadline).await
    }

    /// [`Connection::handle`] with the time by which the connection must
    /// have authenticated (see [`ConnectionLimits::auth_deadline`]).
    pub(crate) async fn handle_until(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        shutdown: ShutdownSignal,
        auth_deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        info!("New connection from: {}", addr);
        let auth = ConnectionAuth::new(password);

        let end = match self {
            Connection::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                Self::serve_with(reader, writer, &executor, limits, auth, shutdown, CloseOrder::ShutdownFirst, auth_deadline)
                    .await
            }
            Connection::Tls(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                Self::serve_with(reader, writer, &executor, limits, auth, shutdown, CloseOrder::DiscardFirst, auth_deadline)
                    .await
            }
            #[cfg(unix)]
            Connection::Unix(stream) => {
                let (reader, writer) = stream.into_split();
                Self::serve_with(reader, writer, &executor, limits, auth, shutdown, CloseOrder::ShutdownFirst, auth_deadline)
                    .await
            }
        };
        end.log(&addr, &limits);

        info!("Connection closed: {}", addr);
        Ok(())
    }

    /// Read one request at a time, execute it and write the reply, until the
    /// peer disconnects, goes idle for too long, sends `QUIT`, sends an
    /// over-long line or a malformed RESP request, or an I/O error occurs.
    ///
    /// Each request is answered in the protocol it arrived in: a RESP
    /// request (first byte `*`) gets a RESP2 reply, anything else is a line
    /// and gets the line protocol's text reply.
    ///
    /// `auth` decides for each request whether it is executed: with a server
    /// password, everything before a successful `AUTH` is refused, and the
    /// connection is closed after too many failed attempts.
    ///
    /// `shutdown` is observed only while waiting for the next request.
    /// Executing a command and writing its reply are never interrupted by it,
    /// so a command that has started is always answered before the
    /// connection closes.
    ///
    /// A line that belongs to an HTTP request ([`is_http_line`]) ends the
    /// connection at once: it is not answered, and nothing that arrived
    /// with it or after it is executed.
    #[cfg(test)]
    async fn serve<R, W>(
        reader: R,
        writer: W,
        executor: &CommandExecutor,
        limits: ConnectionLimits,
        auth: ConnectionAuth,
        shutdown: ShutdownSignal,
    ) -> ServeEnd
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        Self::serve_with(reader, writer, executor, limits, auth, shutdown, CloseOrder::ShutdownFirst, None).await
    }

    /// [`Connection::serve`] for a stream that is closed in `close_order`
    /// after an error reply (see [`close_after_error`]), and that is closed
    /// at `auth_deadline` if it has not authenticated by then.
    #[allow(clippy::too_many_arguments)]
    async fn serve_with<R, W>(
        reader: R,
        mut writer: W,
        executor: &CommandExecutor,
        limits: ConnectionLimits,
        auth: ConnectionAuth,
        mut shutdown: ShutdownSignal,
        close_order: CloseOrder,
        auth_deadline: Option<tokio::time::Instant>,
    ) -> ServeEnd
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        // Dropped when the loop ends: a transaction that was being queued
        // is never run, and the watched keys are forgotten.
        let mut auth = Session::new(auth, &limits);
        let mut reader = BufReader::new(Prefetch::new(reader));
        let mut requests = RequestReader::new();
        let mut reply = Vec::new();

        loop {
            // Dropping the read when shutdown wins loses at most a partly
            // received request, which was never executed.
            let authenticated = auth.is_authenticated();
            let read = tokio::select! {
                biased;
                _ = shutdown.triggered() => {
                    info!("Closing connection for shutdown");
                    break;
                }
                // Looked at before every request, so a peer that keeps
                // sending requests that are refused is closed on time too.
                _ = auth_deadline_passed(auth_deadline, authenticated) => {
                    executor.metrics().auth_timed_out();
                    return ServeEnd::AuthTimeout;
                }
                read = async {
                    let read = requests.read(&mut reader, &limits, authenticated);
                    match limits.idle_timeout {
                        Some(idle) => timeout(idle, read).await.ok(),
                        None => Some(read.await),
                    }
                } => read,
            };
            let read = match read {
                Some(read) => read,
                None => {
                    info!("Closing idle connection");
                    break;
                }
            };

            reply.clear();
            let close = match read {
                Ok(Incoming::Eof) => break,
                Ok(Incoming::LineTooLong) => {
                    // The rest of the line is unread, so the stream cannot be
                    // resynchronised: report the error and close.
                    let limit = line_limit(&limits, authenticated);
                    let _ = writer.write_all(line_too_long(limit).to_string().as_bytes()).await;
                    close_after_error(&mut reader, &mut writer, close_order).await;
                    break;
                }
                Ok(Incoming::Line) if is_http_line(requests.line()) => {
                    // Not answered: a reply would be an HTTP response as
                    // far as the sender is concerned. Whatever else has
                    // arrived (the other headers, the body) is discarded
                    // unread.
                    executor.metrics().http_request_rejected();
                    close_after_error(&mut reader, &mut writer, close_order).await;
                    return ServeEnd::Http;
                }
                Ok(Incoming::Line) => match parse_line(requests.line()) {
                    Some(request) => {
                        let answer = auth.run(request, executor).await;
                        reply.extend_from_slice(answer.response.to_string().as_bytes());
                        answer.close
                    }
                    // A blank line.
                    None => continue,
                },
                Ok(Incoming::Resp(args)) => {
                    let answer = auth.run(Request::from_resp_args(args), executor).await;
                    resp::encode_reply(&answer.response, &answer.shapes, &mut reply);
                    answer.close
                }
                // `*0`: nothing to answer.
                Ok(Incoming::RespEmpty) => continue,
                Ok(Incoming::RespError(message)) => {
                    // The framing is lost, so the stream cannot be
                    // resynchronised: report the error and close.
                    resp::encode_error(&resp_protocol_error(&message), &mut reply);
                    let _ = writer.write_all(&reply).await;
                    close_after_error(&mut reader, &mut writer, close_order).await;
                    break;
                }
                Err(e) => {
                    error!("Failed to read from stream: {}", e);
                    break;
                }
            };

            // A pipelining client may still be sending: keep taking its
            // input in while the reply waits for room, or neither side
            // would ever move again.
            let read_ahead = read_ahead_limit(&limits, auth.is_authenticated());
            if let Err(e) = write_all_reading(&mut writer, &reply, reader.get_mut(), read_ahead).await {
                error!("Failed to write response: {}", e);
                break;
            }
            // Do not keep the memory of one large reply for the rest of the
            // connection.
            if reply.capacity() > MAX_RETAINED_REPLY_BYTES {
                reply = Vec::new();
            }
            if close {
                // QUIT, or too many failed AUTH attempts. The client may
                // have sent more already, so close without resetting the
                // connection.
                info!("Closing connection after QUIT or too many failed AUTH attempts");
                close_after_error(&mut reader, &mut writer, close_order).await;
                break;
            }
        }
        ServeEnd::Closed
    }
}

/// Why a serve loop stopped serving its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServeEnd {
    /// The peer left, the server is shutting down, the connection was idle
    /// for too long, or it was closed after an error or `QUIT`.
    Closed,
    /// The connection had not authenticated by its deadline.
    AuthTimeout,
    /// The peer sent an HTTP request.
    Http,
}

impl ServeEnd {
    /// Say in the log why the connection of `addr` was closed, when the
    /// reason is one an operator wants to see.
    pub(crate) fn log(&self, addr: &str, limits: &ConnectionLimits) {
        match self {
            ServeEnd::Closed => {}
            ServeEnd::AuthTimeout => info!(
                "Closing {}: not authenticated within {:?} of connecting (DISKDB_AUTH_TIMEOUT)",
                addr,
                limits.auth_timeout.unwrap_or_default()
            ),
            ServeEnd::Http => warn!(
                "Closing {}: it sent an HTTP request. This port speaks the DiskDB and Redis protocols, not HTTP; a \
                 web page that makes a browser send requests here may be trying to run commands (a cross-protocol \
                 attack). Nothing of the request was executed",
                addr
            ),
        }
    }
}

/// Completes when a connection that has not authenticated reaches its
/// deadline; never for an authenticated one or without a deadline.
pub(crate) async fn auth_deadline_passed(deadline: Option<tokio::time::Instant>, authenticated: bool) {
    match deadline {
        Some(deadline) if !authenticated => tokio::time::sleep_until(deadline).await,
        _ => std::future::pending().await,
    }
}

/// True if a line of the line protocol is part of an HTTP request: the
/// request line of `POST`, `PUT`, `DELETE`, `PATCH`, `OPTIONS`, `HEAD`,
/// `CONNECT` or `TRACE`, the request line of `GET` (`GET /path HTTP/1.1`),
/// or a `Host:` header.
///
/// A web page can make a browser send an HTTP request to any address the
/// browser can reach, the loopback interface included, and the body of a
/// `POST` is the page's to choose. Read as the line protocol, each header
/// would be an unknown command and each line of the body a command that is
/// run. So a connection that sends such a line is closed, as Redis does for
/// `POST` and `Host:`.
///
/// None of this can be a DiskDB command. No command has one of those
/// method names or starts with `Host:`, and the names are compared as a
/// whole first word, so `DEL`, `HEADERS`, `PUTX` and the like are not
/// touched. `GET` is a command, with exactly one argument: a line whose
/// third and last word begins with `HTTP/` was never a valid `GET`. RESP
/// requests are not lines and never get here, so a key or value may hold
/// any of these words.
pub(crate) fn is_http_line(line: &[u8]) -> bool {
    let mut words = line.split(|byte| byte.is_ascii_whitespace()).filter(|word| !word.is_empty());
    let Some(first) = words.next() else {
        return false;
    };
    const METHODS: [&[u8]; 8] = [b"POST", b"PUT", b"DELETE", b"PATCH", b"OPTIONS", b"HEAD", b"CONNECT", b"TRACE"];
    if METHODS.iter().any(|method| first.eq_ignore_ascii_case(method)) {
        return true;
    }
    // `Host:example` and `Host: example` are both valid headers.
    if first.len() >= 5 && first[..5].eq_ignore_ascii_case(b"host:") {
        return true;
    }
    if first.eq_ignore_ascii_case(b"GET") {
        let (target, version, more) = (words.next(), words.next(), words.next());
        return matches!((target, version, more), (Some(_), Some(version), None)
            if version.len() >= 5 && version[..5].eq_ignore_ascii_case(b"http/"));
    }
    false
}

/// The read half of a connection, able to take input in while a reply is
/// being written.
///
/// A client may send many requests before it reads any reply (a pipeline).
/// The replies to the first ones then fill the socket towards a client that
/// is still busy sending, the server waits for room, and if it did not read
/// meanwhile the client's send would wait for the server in turn: neither
/// side would ever move again. So while a reply cannot be written,
/// [`write_all_reading`] moves input from the socket into this buffer, up
/// to a limit, which lets the client finish sending and start reading.
///
/// The buffer holds requests, not replies, and requests that were not
/// executed yet: a client that never reads makes the server hold at most
/// the limit, and then nothing more is read from it, as before.
pub(crate) struct Prefetch<R> {
    inner: R,
    /// Input taken in ahead of time; `buffer[start..]` is still to be read.
    buffer: Vec<u8>,
    start: usize,
    /// The peer has closed its side; set while reading ahead.
    eof: bool,
    /// A read error met while reading ahead, reported once the buffered
    /// input has been read.
    error: Option<std::io::Error>,
}

impl<R: AsyncRead + Unpin> Prefetch<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self { inner, buffer: Vec::new(), start: 0, eof: false, error: None }
    }

    fn buffered(&self) -> usize {
        self.buffer.len() - self.start
    }

    /// Move input from the socket into the buffer, as long as it holds less
    /// than `limit` bytes. `Ready(true)` means something was read;
    /// `Ready(false)` that nothing more will be (the buffer is full, or the
    /// stream has ended or failed); `Pending` that the socket has nothing
    /// now and the task is woken when it does.
    fn poll_read_ahead(&mut self, cx: &mut std::task::Context<'_>, limit: usize) -> std::task::Poll<bool> {
        use std::task::Poll;
        const CHUNK: usize = 64 * 1024;

        if self.eof || self.error.is_some() || self.buffered() >= limit {
            return Poll::Ready(false);
        }
        if self.start > 0 && self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        }
        let filled = self.buffer.len();
        self.buffer.resize(filled + CHUNK.min(limit - self.buffered()), 0);
        let mut space = tokio::io::ReadBuf::new(&mut self.buffer[filled..]);
        let read = std::pin::Pin::new(&mut self.inner).poll_read(cx, &mut space);
        let received = space.filled().len();
        self.buffer.truncate(filled + received);
        match read {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) if received == 0 => {
                self.eof = true;
                Poll::Ready(false)
            }
            Poll::Ready(Ok(())) => Poll::Ready(true),
            Poll::Ready(Err(e)) => {
                self.error = Some(e);
                Poll::Ready(false)
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Prefetch<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        /// A backlog buffer larger than this is given back once it is read.
        const KEEP: usize = 64 * 1024;

        let this = &mut *self;
        if this.buffered() > 0 {
            let count = this.buffered().min(buf.remaining());
            buf.put_slice(&this.buffer[this.start..this.start + count]);
            this.start += count;
            if this.buffered() == 0 {
                this.start = 0;
                if this.buffer.capacity() > KEEP {
                    this.buffer = Vec::new();
                } else {
                    this.buffer.clear();
                }
            }
            return Poll::Ready(Ok(()));
        }
        if let Some(error) = this.error.take() {
            return Poll::Ready(Err(error));
        }
        if this.eof {
            return Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

/// Write all of `data`, and whenever the writer has no room, take input in
/// from `input` meanwhile (at most `limit` bytes of it are held). See
/// [`Prefetch`]. With a `limit` of 0 this is `write_all`.
pub(crate) async fn write_all_reading<W, R>(
    writer: &mut W,
    data: &[u8],
    input: &mut Prefetch<R>,
    limit: usize,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    use std::task::Poll;

    let mut written = 0;
    std::future::poll_fn(|cx| {
        while written < data.len() {
            match std::pin::Pin::new(&mut *writer).poll_write(cx, &data[written..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(count)) => written += count,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {
                    // No room: the task is woken when there is some. Until
                    // then read ahead; each piece that arrives is a reason
                    // to try the write again, and to read on.
                    match input.poll_read_ahead(cx, limit) {
                        Poll::Ready(true) => continue,
                        Poll::Ready(false) | Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
        Poll::Ready(Ok(()))
    })
    .await
}

/// The most input [`write_all_reading`] holds for a connection: what one
/// request may be at most, and nothing before the connection has
/// authenticated.
pub(crate) fn read_ahead_limit(limits: &ConnectionLimits, authenticated: bool) -> usize {
    if authenticated {
        limits.max_request_bytes
    } else {
        0
    }
}

/// Largest reply buffer a connection keeps between requests.
const MAX_RETAINED_REPLY_BYTES: usize = 64 * 1024;

/// One request as it arrived, in either protocol.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Incoming {
    /// The peer closed the connection. A partly received request, in
    /// either protocol, is dropped.
    Eof,
    /// A line-protocol request: the line is in [`RequestReader::line`].
    Line,
    /// A line longer than the limit. The rest of it is unread.
    LineTooLong,
    /// The arguments of a RESP request, command name first.
    Resp(Vec<Vec<u8>>),
    /// A RESP request with no arguments, which gets no reply.
    RespEmpty,
    /// Malformed or over-sized RESP. The stream cannot be resynchronised.
    RespError(String),
}

/// Reads requests of both protocols from one connection.
///
/// The protocol is detected per request from its first byte: `*` starts a
/// RESP array, anything else a line. A line is read with
/// [`read_line_limited`]; a RESP request is fed to a [`resp::Decoder`] as
/// its bytes arrive, so nothing is allocated for bytes that were only
/// announced.
pub(crate) struct RequestReader {
    line: Vec<u8>,
    decoder: resp::Decoder,
}

impl RequestReader {
    pub(crate) fn new() -> Self {
        Self { line: Vec::new(), decoder: resp::Decoder::new() }
    }

    /// The line that the last [`Incoming::Line`] refers to.
    pub(crate) fn line(&self) -> &[u8] {
        &self.line
    }

    /// Read the next request. `authenticated` selects the size limits (see
    /// [`resp_limits`] and [`line_limit`]).
    ///
    /// If the returned future is dropped before it completes, the partly
    /// received request is lost and the connection must be closed.
    pub(crate) async fn read<R>(
        &mut self,
        reader: &mut R,
        limits: &ConnectionLimits,
        authenticated: bool,
    ) -> std::io::Result<Incoming>
    where
        R: AsyncBufRead + Unpin,
    {
        match reader.fill_buf().await?.first() {
            None => return Ok(Incoming::Eof),
            Some(b'*') => {}
            Some(_) => {
                let max_bytes = line_limit(limits, authenticated);
                return Ok(match read_line_limited(reader, &mut self.line, max_bytes).await? {
                    LineRead::Eof => Incoming::Eof,
                    LineRead::Line => Incoming::Line,
                    LineRead::TooLong => Incoming::LineTooLong,
                });
            }
        }

        let resp_limits = resp_limits(limits, authenticated);
        self.decoder.reset();
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(Incoming::Eof);
            }
            let (used, status) = self.decoder.feed(available, &resp_limits);
            reader.consume(used);
            match status {
                resp::Status::NeedMore => {}
                resp::Status::Request => return Ok(Incoming::Resp(self.decoder.take_args())),
                resp::Status::Empty => return Ok(Incoming::RespEmpty),
                resp::Status::Error(message) => return Ok(Incoming::RespError(message)),
            }
        }
    }
}

/// The size limits for the next RESP request of a connection. Before the
/// connection has authenticated (which only happens when the server has a
/// password) the limits are much smaller, so that a peer that has not
/// shown the password cannot make the server buffer a large request.
pub(crate) fn resp_limits(limits: &ConnectionLimits, authenticated: bool) -> resp::Limits {
    if authenticated {
        resp::Limits {
            max_args: limits.max_request_args,
            max_bytes: limits.max_request_bytes,
            unauthenticated: false,
        }
    } else {
        resp::Limits {
            max_args: limits.max_request_args.min(UNAUTHENTICATED_MAX_REQUEST_ARGS),
            max_bytes: limits.max_request_bytes.min(UNAUTHENTICATED_MAX_REQUEST_BYTES),
            unauthenticated: true,
        }
    }
}

/// The longest line the next line-protocol request of a connection may be.
/// Like [`resp_limits`]: before the connection has authenticated, a peer
/// that has not shown the password cannot make the server buffer more than
/// [`UNAUTHENTICATED_MAX_REQUEST_BYTES`] of one request.
pub(crate) fn line_limit(limits: &ConnectionLimits, authenticated: bool) -> usize {
    if authenticated {
        limits.max_line_bytes
    } else {
        limits.max_line_bytes.min(UNAUTHENTICATED_MAX_REQUEST_BYTES)
    }
}

/// The text of the error reply to malformed RESP.
pub(crate) fn resp_protocol_error(message: &str) -> String {
    format!("ERR Protocol error: {}", message)
}

/// Outcome of reading one request line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    /// The peer closed the connection. Bytes it sent after the last
    /// newline are not a line and are dropped.
    Eof,
    /// A line is in the buffer, including its newline.
    Line,
    /// The line is longer than the limit. The buffer contents are unspecified.
    TooLong,
}

/// Read one line into `buf`, giving up as soon as it grows past `max_bytes`
/// (not counting the line terminator) so a client cannot make the server
/// buffer an unbounded amount of data.
///
/// A line ends with a newline. If the stream ends first, what was received
/// is not a line: a request that was cut short by a lost connection (`SET k
/// val` of `SET k value`) must not be executed as if it were whole. RESP
/// requests and Redis's inline commands are treated the same way.
pub(crate) async fn read_line_limited<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            buf.clear();
            return Ok(LineRead::Eof);
        }

        match available.iter().position(|&b| b == b'\n') {
            Some(newline) => {
                // Allow for a "\r" before the newline.
                let content = &available[..newline];
                let content_len = buf.len() + content.len()
                    - usize::from(content.last() == Some(&b'\r'));
                let too_long = content_len > max_bytes;
                if !too_long {
                    buf.extend_from_slice(&available[..=newline]);
                }
                reader.consume(newline + 1);
                return Ok(if too_long { LineRead::TooLong } else { LineRead::Line });
            }
            None => {
                let len = available.len();
                // One spare byte for a "\r" that may precede the newline.
                if buf.len() + len > max_bytes + 1 {
                    reader.consume(len);
                    return Ok(LineRead::TooLong);
                }
                buf.extend_from_slice(available);
                reader.consume(len);
            }
        }
    }
}

/// The order in which [`close_after_error`] ends our side of a connection
/// and discards the client's pending input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseOrder {
    /// Shut down the write side, then discard input. Right for TCP and Unix
    /// sockets: the client sees the end of the stream at once, and the
    /// socket stays readable.
    ShutdownFirst,
    /// Discard input, then shut down. Needed for TLS: shutting down ends
    /// the session, after which nothing can be read from it.
    DiscardFirst,
}

/// Close a connection whose client may still be sending.
///
/// Closing a socket that has unread input makes the kernel reset the
/// connection at once. A reset throws away replies that are still waiting
/// in our send buffer (small writes are held back there until earlier ones
/// are acknowledged) and can discard replies the client has not read yet.
/// So the client's input is discarded, bounded in both time and size,
/// before the caller drops the connection.
///
/// On a plain socket our side is finished first, so a client that waits for
/// the end of the stream gets it immediately. A TLS session cannot be read
/// after it has been shut down, so there the input is discarded first: a
/// client that neither closes nor stops sending sees the end of the stream
/// only after the bound has passed.
pub(crate) async fn close_after_error<R, W>(reader: &mut R, writer: &mut W, order: CloseOrder)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    const MAX_DISCARD: usize = 1024 * 1024;
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

    if order == CloseOrder::ShutdownFirst {
        let _ = writer.shutdown().await;
    } else {
        let _ = writer.flush().await;
    }
    let _ = timeout(MAX_WAIT, async {
        let mut discarded = 0;
        while discarded < MAX_DISCARD {
            match reader.fill_buf().await {
                Ok(available) if !available.is_empty() => {
                    let len = available.len();
                    reader.consume(len);
                    discarded += len;
                }
                _ => break,
            }
        }
    })
    .await;
    if order == CloseOrder::DiscardFirst {
        let _ = writer.shutdown().await;
    }
}

pub(crate) fn line_too_long(max_bytes: usize) -> Response {
    Response::Error(format!("Protocol error: line exceeds {} bytes", max_bytes))
}

/// Decode a raw request line. `None` means the line was blank.
pub(crate) fn parse_line(line: &[u8]) -> Option<Result<Request>> {
    match std::str::from_utf8(line) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(Request::parse(text)),
        Err(_) => Some(Err(DiskDBError::Protocol("request is not valid UTF-8".to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read every line from `input` through a reader with a tiny internal
    /// buffer, so lines span several `fill_buf` calls.
    async fn read_all(input: &[u8], max: usize) -> Vec<(LineRead, Vec<u8>)> {
        let mut reader = BufReader::with_capacity(4, input);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            let read = read_line_limited(&mut reader, &mut buf, max).await.unwrap();
            let done = read != LineRead::Line;
            out.push((read, buf.clone()));
            if done {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn reads_lines_and_reports_eof() {
        let lines = read_all(b"PING\nGET key\n", 100).await;
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], (LineRead::Line, b"PING\n".to_vec()));
        assert_eq!(lines[1], (LineRead::Line, b"GET key\n".to_vec()));
        assert_eq!(lines[2].0, LineRead::Eof);
    }

    #[tokio::test]
    async fn final_line_without_newline_is_not_a_line() {
        let lines = read_all(b"PING", 100).await;
        assert_eq!(lines, [(LineRead::Eof, Vec::new())]);
        // The complete lines before it are.
        let lines = read_all(b"SET a 1\nSET b val", 100).await;
        assert_eq!(lines, [(LineRead::Line, b"SET a 1\n".to_vec()), (LineRead::Eof, Vec::new())]);
    }

    #[test]
    fn the_line_limit_is_smaller_before_authentication() {
        let limits = ConnectionLimits::default();
        assert_eq!(line_limit(&limits, true), limits.max_line_bytes);
        assert_eq!(line_limit(&limits, false), UNAUTHENTICATED_MAX_REQUEST_BYTES);
        // A configured limit below the cap stays.
        let small = ConnectionLimits { max_line_bytes: 100, ..limits };
        assert_eq!(line_limit(&small, false), 100);
    }

    #[tokio::test]
    async fn line_at_the_limit_is_accepted_with_either_terminator() {
        assert_eq!(read_all(b"12345678\n", 8).await[0], (LineRead::Line, b"12345678\n".to_vec()));
        assert_eq!(read_all(b"12345678\r\n", 8).await[0], (LineRead::Line, b"12345678\r\n".to_vec()));
    }

    #[tokio::test]
    async fn line_over_the_limit_is_rejected() {
        assert_eq!(read_all(b"123456789\n", 8).await[0].0, LineRead::TooLong);
        assert_eq!(read_all(b"123456789\r\n", 8).await[0].0, LineRead::TooLong);
        // No newline at all: rejected without waiting for the rest.
        assert_eq!(read_all(&[b'x'; 1000], 8).await[0].0, LineRead::TooLong);
    }

    use crate::shutdown::{self, DataThenShutdown};
    use crate::storage::rocksdb_storage::RocksDBStorage;
    use crate::storage::Storage;
    use std::time::Duration;

    /// Only reached if the loop never observes the shutdown.
    const DEADLINE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn shutdown_closes_an_idle_connection() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage);
        let (trigger, signal) = shutdown::channel();
        // A client that never sends anything.
        let reader = DataThenShutdown { data: None, trigger: shutdown::channel().0 };
        let mut output = Vec::new();
        trigger.trigger();

        timeout(DEADLINE, Connection::serve(reader, &mut output, &executor, ConnectionLimits::default(), ConnectionAuth::open(), signal))
            .await
            .expect("an idle connection did not close on shutdown");
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn shutdown_answers_the_command_in_flight_and_reads_nothing_more() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        let (trigger, signal) = shutdown::channel();
        // Shutdown fires while the first command is being received.
        let reader = DataThenShutdown { data: Some(b"SET a 1\nSET b 2\n".to_vec()), trigger };
        let mut output = Vec::new();

        timeout(DEADLINE, Connection::serve(reader, &mut output, &executor, ConnectionLimits::default(), ConnectionAuth::open(), signal))
            .await
            .expect("the connection did not close on shutdown");

        assert_eq!(output, b"OK\n", "exactly the command in flight is answered");
        assert!(storage.get("a").await.unwrap().is_some());
        assert!(storage.get("b").await.unwrap().is_none(), "a command was read after shutdown");
    }

    #[test]
    fn blank_and_invalid_lines() {
        assert!(parse_line(b"  \r\n").is_none());
        assert!(matches!(parse_line(b"PING\n"), Some(Ok(Request::Ping))));
        assert!(matches!(parse_line(&[b'G', 0xff, b'\n']), Some(Err(_))));
    }

    async fn serve_input(input: &[u8], auth: ConnectionAuth) -> (Arc<dyn Storage>, String) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        let (_trigger, signal) = shutdown::channel();
        let mut output = Vec::new();
        timeout(DEADLINE, Connection::serve(input, &mut output, &executor, ConnectionLimits::default(), auth, signal))
            .await
            .expect("the connection did not close at end of input");
        (storage, String::from_utf8(output).unwrap())
    }

    fn password_auth() -> ConnectionAuth {
        ConnectionAuth::new(Some(Arc::new(Password::new("pw"))))
    }

    #[tokio::test]
    async fn requests_are_refused_until_auth_succeeds() {
        let (storage, output) = serve_input(b"SET before 1\nAUTH pw\nSET after 2\n", password_auth()).await;
        assert_eq!(output, "ERROR: NOAUTH Authentication required.\nOK\nOK\n");
        assert!(storage.get("before").await.unwrap().is_none(), "a request ahead of AUTH was executed");
        assert!(storage.get("after").await.unwrap().is_some());
    }

    async fn read_requests(input: &[u8], capacity: usize, limits: &ConnectionLimits) -> Vec<Incoming> {
        let mut reader = BufReader::with_capacity(capacity, input);
        let mut requests = RequestReader::new();
        let mut out = Vec::new();
        loop {
            let incoming = requests.read(&mut reader, limits, true).await.unwrap();
            let done = matches!(incoming, Incoming::Eof | Incoming::LineTooLong | Incoming::RespError(_));
            out.push(incoming);
            if done {
                return out;
            }
        }
    }

    fn resp_args(args: &[&[u8]]) -> Incoming {
        Incoming::Resp(args.iter().map(|arg| arg.to_vec()).collect())
    }

    #[tokio::test]
    async fn the_protocol_is_detected_for_each_request() {
        let input = b"PING\n*2\r\n$3\r\nGET\r\n$3\r\na\nb\r\nGET k\r\n*0\r\n\r\n*1\r\n$4\r\nPING\r\n";
        for capacity in [1, 3, 8192] {
            let read = read_requests(input, capacity, &ConnectionLimits::default()).await;
            assert_eq!(
                read,
                vec![
                    Incoming::Line,
                    resp_args(&[b"GET", b"a\nb"]),
                    Incoming::Line,
                    Incoming::RespEmpty,
                    // The blank line.
                    Incoming::Line,
                    resp_args(&[b"PING"]),
                    Incoming::Eof,
                ],
                "capacity {}",
                capacity
            );
        }
    }

    #[tokio::test]
    async fn a_partial_resp_request_at_end_of_input_is_dropped() {
        let read = read_requests(b"*2\r\n$3\r\nGET\r\n$3\r\nab", 4, &ConnectionLimits::default()).await;
        assert_eq!(read, vec![Incoming::Eof]);
    }

    #[tokio::test]
    async fn each_protocol_has_its_own_size_limit() {
        let limits = ConnectionLimits { max_line_bytes: 8, max_request_bytes: 64, ..ConnectionLimits::default() };
        // A RESP request longer than the line limit.
        let read = read_requests(b"*2\r\n$4\r\nECHO\r\n$20\r\n01234567890123456789\r\n", 4, &limits).await;
        assert_eq!(read[0], resp_args(&[b"ECHO", b"01234567890123456789"]));
        // One past the RESP limit.
        let read = read_requests(b"*2\r\n$4\r\nECHO\r\n$50\r\n", 4, &limits).await;
        assert_eq!(read, vec![Incoming::RespError("request exceeds 64 bytes".to_string())]);
        // The line limit still governs lines.
        assert_eq!(read_requests(b"ECHO 0123456789\n", 4, &limits).await, vec![Incoming::LineTooLong]);
    }

    #[test]
    fn unauthenticated_connections_get_the_reduced_limits() {
        let limits = ConnectionLimits::default();
        let full = resp_limits(&limits, true);
        assert_eq!((full.max_args, full.max_bytes), (1024 * 1024, 64 * 1024 * 1024));
        let reduced = resp_limits(&limits, false);
        assert_eq!((reduced.max_args, reduced.max_bytes), (10, 16 * 1024));
        // A configured limit below the reduced one wins.
        let small = ConnectionLimits { max_request_bytes: 100, ..limits };
        assert_eq!(resp_limits(&small, false).max_bytes, 100);
    }

    async fn serve_bytes(input: &[u8], auth: ConnectionAuth) -> (Arc<dyn Storage>, Vec<u8>) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        let (_trigger, signal) = shutdown::channel();
        let mut output = Vec::new();
        timeout(DEADLINE, Connection::serve(input, &mut output, &executor, ConnectionLimits::default(), auth, signal))
            .await
            .expect("the connection did not close at end of input");
        (storage, output)
    }

    #[tokio::test]
    async fn each_request_is_answered_in_its_own_protocol() {
        let input = b"SET a 1\n*3\r\n$3\r\nSET\r\n$1\r\nb\r\n$3\r\nx y\r\nGET b\n*2\r\n$3\r\nGET\r\n$1\r\na\r\n*2\r\n$3\r\nGET\r\n$4\r\nnone\r\nGET none\n";
        let (_storage, output) = serve_bytes(input, ConnectionAuth::open()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "OK\n+OK\r\nx y\n$1\r\n1\r\n$-1\r\n(nil)\n");
    }

    #[tokio::test]
    async fn malformed_resp_is_reported_and_nothing_after_it_is_read() {
        let (storage, output) =
            serve_bytes(b"*1\r\n$4\r\nPING\r\n*1\r\n:5\r\nSET late 1\n", ConnectionAuth::open()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "+PONG\r\n-ERR Protocol error: expected '$', got ':'\r\n");
        assert!(storage.get("late").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn quit_is_answered_and_nothing_after_it_is_read() {
        let (storage, output) = serve_bytes(b"*1\r\n$4\r\nQUIT\r\nSET late 1\n", ConnectionAuth::open()).await;
        assert_eq!(output, b"+OK\r\n");
        assert!(storage.get("late").await.unwrap().is_none());
        let (storage, output) = serve_bytes(b"QUIT\nSET late 1\n", ConnectionAuth::open()).await;
        assert_eq!(output, b"OK\n");
        assert!(storage.get("late").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn resp_requests_are_refused_until_auth_succeeds() {
        let input = b"*3\r\n$3\r\nSET\r\n$6\r\nbefore\r\n$1\r\n1\r\n*2\r\n$4\r\nAUTH\r\n$2\r\npw\r\n*3\r\n$3\r\nSET\r\n$5\r\nafter\r\n$1\r\n2\r\n";
        let (storage, output) = serve_bytes(input, password_auth()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "-NOAUTH Authentication required.\r\n+OK\r\n+OK\r\n");
        assert!(storage.get("before").await.unwrap().is_none());
        assert!(storage.get("after").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_reduced_limits_apply_until_auth_succeeds() {
        // Eleven arguments: one more than an unauthenticated connection may send.
        let mut big = b"*11\r\n$5\r\nRPUSH\r\n$1\r\nl\r\n".to_vec();
        big.extend_from_slice(&b"$1\r\nx\r\n".repeat(9));

        let (storage, output) = serve_bytes(&big, password_auth()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "-ERR Protocol error: unauthenticated multibulk length\r\n");
        assert!(storage.get("l").await.unwrap().is_none());

        let mut input = b"*2\r\n$4\r\nAUTH\r\n$2\r\npw\r\n".to_vec();
        input.extend_from_slice(&big);
        let (storage, output) = serve_bytes(&input, password_auth()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "+OK\r\n:9\r\n");
        assert!(storage.get("l").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn shutdown_drops_a_half_received_resp_request() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        let (trigger, signal) = shutdown::channel();
        // Shutdown fires while the second request is incomplete, and the
        // rest of it never arrives.
        let data = b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n*3\r\n$3\r\nSET\r\n$1\r\nb\r\n$5\r\nab".to_vec();
        let reader = DataThenShutdown { data: Some(data), trigger };
        let mut output = Vec::new();

        timeout(DEADLINE, Connection::serve(reader, &mut output, &executor, ConnectionLimits::default(), ConnectionAuth::open(), signal))
            .await
            .expect("the connection did not close on shutdown");

        assert_eq!(output, b"+OK\r\n", "exactly the complete request is answered");
        assert!(storage.get("a").await.unwrap().is_some());
        assert!(storage.get("b").await.unwrap().is_none(), "an incomplete request was executed");
    }

    #[tokio::test]
    async fn shutdown_interrupts_a_read_that_is_inside_a_resp_request() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        // The request is half received and the trigger fires later, while
        // the loop is waiting inside the request.
        let (trigger, signal) = shutdown::channel();
        let reader = DataThenShutdown {
            data: Some(b"*3\r\n$3\r\nSET\r\n$1\r\nb\r\n$5\r\nab".to_vec()),
            trigger: shutdown::channel().0,
        };
        let mut output = Vec::new();
        {
            let serve = Connection::serve(reader, &mut output, &executor, ConnectionLimits::default(), ConnectionAuth::open(), signal);
            tokio::pin!(serve);
            // Let the loop consume the data and block in the read.
            for _ in 0..10 {
                tokio::select! {
                    biased;
                    _ = &mut serve => panic!("the connection closed before shutdown"),
                    _ = tokio::task::yield_now() => {}
                }
            }
            trigger.trigger();
            timeout(DEADLINE, serve).await.expect("the connection did not close on shutdown");
        }

        assert!(output.is_empty());
        assert!(storage.get("b").await.unwrap().is_none());
    }

    /// Whatever arrives, the loop answers or closes; it never panics or
    /// waits for something other than input.
    #[tokio::test]
    async fn pseudo_random_input_never_panics_or_hangs() {
        for seed in 0..300 {
            let input = resp::fuzz_input(seed, 1 + (seed as usize % 60));
            serve_bytes(&input, ConnectionAuth::open()).await;
            serve_bytes(&input, password_auth()).await;
        }
    }

    /// A writer that records when it was shut down, in a log shared with
    /// `LoggedReader`.
    struct LoggedWriter(Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl AsyncWrite for LoggedWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            self.0.lock().unwrap().push("shutdown");
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A reader that records each read that returned data and the end of
    /// its input.
    struct LoggedReader {
        input: &'static [u8],
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl AsyncRead for LoggedReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let take = self.input.len().min(buf.remaining());
            buf.put_slice(&self.input[..take]);
            self.input = &self.input[take..];
            self.log.lock().unwrap().push(if take > 0 { "read" } else { "eof" });
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// What `serve_with` does, in order, to a stream whose client sent five
    /// failed `AUTH`s followed by more input.
    async fn close_events(order: CloseOrder) -> Vec<&'static str> {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage);
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        // The lockout is reached within the first read; the rest of the
        // input is longer than the read buffer.
        let input: &'static [u8] = Vec::leak([b"AUTH no\n".repeat(5), vec![b'x'; 20_000]].concat());
        let reader = LoggedReader { input, log: log.clone() };
        let writer = LoggedWriter(log.clone());
        let (_trigger, signal) = shutdown::channel();
        timeout(
            DEADLINE,
            Connection::serve_with(reader, writer, &executor, ConnectionLimits::default(), password_auth(), signal, order, None),
        )
        .await
        .expect("the connection did not close");
        let events = log.lock().unwrap().clone();
        events
    }

    #[tokio::test]
    async fn a_plain_stream_is_shut_down_before_pending_input_is_discarded() {
        let events = close_events(CloseOrder::ShutdownFirst).await;
        assert_eq!(events.first(), Some(&"read"));
        assert_eq!(events[1], "shutdown", "{:?}", events);
        assert!(events[2..].iter().filter(|event| **event == "read").count() >= 2, "{:?}", events);
        assert_eq!(events.last(), Some(&"eof"));
    }

    #[tokio::test]
    async fn a_tls_stream_is_shut_down_after_pending_input_is_discarded() {
        let events = close_events(CloseOrder::DiscardFirst).await;
        assert!(events.iter().filter(|event| **event == "read").count() >= 3, "{:?}", events);
        assert_eq!(events[events.len() - 2..], ["eof", "shutdown"], "{:?}", events);
        assert_eq!(events.iter().filter(|event| **event == "shutdown").count(), 1, "{:?}", events);
    }

    #[test]
    fn http_lines_are_recognised_and_commands_are_not() {
        for line in [
            &b"POST / HTTP/1.1\r\n"[..],
            b"post /\n",
            b"POST\n",
            b"  PUT /x HTTP/1.1\n",
            b"DELETE /x HTTP/1.1\n",
            b"PATCH /x HTTP/1.1\n",
            b"OPTIONS * HTTP/1.1\n",
            b"HEAD / HTTP/1.0\n",
            b"CONNECT example.com:443 HTTP/1.1\n",
            b"TRACE / HTTP/1.1\n",
            b"Host: 127.0.0.1:6380\r\n",
            b"host:localhost\n",
            b"HOST: x\n",
            b"GET / HTTP/1.1\r\n",
            b"get /a/b?c=d http/1.0\n",
            b"GET\t/\tHTTP/2\n",
        ] {
            assert!(is_http_line(line), "{:?}", String::from_utf8_lossy(line));
        }
        for line in [
            &b"GET key\n"[..],
            b"GET /path\n",
            b"GET HTTP/1.1\n",
            b"GET a b\n",
            b"GET / HTTP/1.1 extra\n",
            b"GET / HTTPS\n",
            b"GETEX / HTTP/1.1\n",
            b"SET key POST\n",
            b"SET Host: value\n",
            b"DEL a\n",
            b"POSTS\n",
            b"PUTX a\n",
            b"HEADER\n",
            b"Hostname: x\n",
            b"Hos\n",
            b"ECHO Host: x\n",
            b"\r\n",
            b"",
            b"User-Agent: curl/8.7.1\r\n",
        ] {
            assert!(!is_http_line(line), "{:?}", String::from_utf8_lossy(line));
        }
    }

    #[tokio::test]
    async fn an_http_request_is_not_answered_and_its_body_is_not_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        for auth in [ConnectionAuth::open(), password_auth()] {
            let (_trigger, signal) = shutdown::channel();
            let input: &[u8] = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 28\r\n\r\nSET victim pwned\nBACKUP web\n";
            let mut output = Vec::new();
            let end = timeout(DEADLINE, Connection::serve(input, &mut output, &executor, ConnectionLimits::default(), auth, signal))
                .await
                .expect("the connection did not close");
            assert_eq!(end, ServeEnd::Http);
            assert!(output.is_empty(), "{:?}", String::from_utf8_lossy(&output));
            assert!(storage.get("victim").await.unwrap().is_none());
        }
        assert_eq!(executor.metrics().rejected_http_requests(), 2);
    }

    /// The deadline is a point in time: requests that are refused do not
    /// move it, and an authenticated connection has none.
    #[tokio::test]
    async fn an_unauthenticated_connection_is_closed_at_its_deadline() {
        const LIMIT: Duration = Duration::from_millis(600);
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = Arc::new(CommandExecutor::new(storage));
        let started = tokio::time::Instant::now();
        let deadline = started + LIMIT;

        // One connection keeps sending a command that is refused, the
        // other authenticates and goes quiet.
        let mut tasks = Vec::new();
        let mut clients = Vec::new();
        for _ in 0..2 {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(server);
            let (trigger, signal) = shutdown::channel();
            let executor = executor.clone();
            tasks.push(tokio::spawn(async move {
                let _trigger = trigger;
                Connection::serve_with(
                    reader,
                    writer,
                    &executor,
                    ConnectionLimits::default(),
                    password_auth(),
                    signal,
                    CloseOrder::ShutdownFirst,
                    Some(deadline),
                )
                .await
            }));
            clients.push(client);
        }
        let mut authenticated = clients.pop().unwrap();
        let mut refused = clients.pop().unwrap();
        authenticated.write_all(b"AUTH pw\n").await.unwrap();
        let mut reply = [0u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut authenticated, &mut reply).await.unwrap();
        assert_eq!(&reply, b"OK\n");

        let closed = tasks.remove(0);
        while !closed.is_finished() {
            assert!(started.elapsed() < DEADLINE, "refused commands kept the connection open");
            // The server stops reading once it has closed.
            let _ = refused.write_all(b"GET key\n").await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(closed.await.unwrap(), ServeEnd::AuthTimeout);
        assert!(started.elapsed() >= LIMIT, "closed before the deadline");
        assert_eq!(executor.metrics().auth_timeouts(), 1);

        // Past the deadline the authenticated one is still served.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!tasks[0].is_finished());
        authenticated.write_all(b"PING\n").await.unwrap();
        let mut reply = [0u8; 5];
        tokio::io::AsyncReadExt::read_exact(&mut authenticated, &mut reply).await.unwrap();
        assert_eq!(&reply, b"PONG\n");
        drop(authenticated);
        assert_eq!(tasks.remove(0).await.unwrap(), ServeEnd::Closed);
    }

    #[tokio::test]
    async fn nothing_is_read_after_too_many_failed_attempts() {
        let mut input = b"AUTH no\n".repeat(crate::auth::MAX_AUTH_FAILURES as usize);
        input.extend_from_slice(b"AUTH pw\nSET late 1\n");
        let (storage, output) = serve_input(&input, password_auth()).await;
        let wrong = "ERROR: WRONGPASS invalid username-password pair or user is disabled.\n";
        assert_eq!(output, wrong.repeat(crate::auth::MAX_AUTH_FAILURES as usize));
        assert!(storage.get("late").await.unwrap().is_none(), "a request behind the lockout was executed");
    }
}
