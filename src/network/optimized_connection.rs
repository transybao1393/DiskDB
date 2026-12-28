use crate::auth::{ConnectionAuth, Password};
use crate::commands::CommandExecutor;
use crate::config::ConnectionLimits;
use crate::connection::{
    auth_deadline_passed, close_after_error, is_http_line, line_limit, parse_line, read_ahead_limit, resp_limits,
    resp_protocol_error, write_all_reading, CloseOrder, Incoming, Prefetch, RequestReader, ServeEnd,
};
use crate::error::{Result, DiskDBError};
use crate::network::buffer_pool::{BufferPool, GLOBAL_BUFFER_POOL};
use crate::protocol::Request;
use crate::resp;
use crate::session::Session;
use crate::shutdown::ShutdownSignal;
use bytes::{BufMut, BytesMut};
use log::{error, info, trace};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_native_tls::TlsStream;

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PIPELINE_DEPTH: usize = 100;

/// A request waiting in a batch, with the protocol its reply is due in.
enum Queued {
    /// A line-protocol request.
    Line(Result<Request>),
    /// A RESP request.
    Resp(Result<Request>),
    /// Malformed RESP. Answered with a protocol error whatever the
    /// authentication state; the connection closes after the batch.
    RespProtocolError(String),
}

pub enum OptimizedConnection {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
    /// A client on the Unix domain socket. Never wrapped in TLS, and the TCP
    /// socket options set by `accept` do not apply.
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl OptimizedConnection {
    /// Create an optimized TCP connection with custom socket options
    pub async fn accept(stream: TcpStream, _addr: SocketAddr) -> Result<Self> {
        // Set TCP options for better performance
        let sock_ref = socket2::SockRef::from(&stream);
        
        // Enable TCP_NODELAY for low latency
        sock_ref.set_nodelay(true)?;
        
        // Set socket buffer sizes for better throughput
        let _ = sock_ref.set_recv_buffer_size(256 * 1024);
        let _ = sock_ref.set_send_buffer_size(256 * 1024);
        
        // Enable TCP keepalive
        sock_ref.set_keepalive(true)?;
        
        #[cfg(target_os = "linux")]
        {
            // Linux-specific optimizations
            use std::os::unix::io::AsRawFd;
            let fd = stream.as_raw_fd();
            
            // Enable TCP_QUICKACK for faster ACKs
            unsafe {
                let enable: i32 = 1;
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    12, // TCP_QUICKACK
                    &enable as *const _ as *const libc::c_void,
                    std::mem::size_of::<i32>() as libc::socklen_t,
                );
            }
        }
        
        Ok(OptimizedConnection::Plain(stream))
    }
    
    /// Handle the connection with optimizations.
    ///
    /// On a server with a password the connection has
    /// `limits.auth_timeout`, counted from this call, to authenticate. The
    /// server counts from the moment the connection was accepted instead,
    /// which includes a TLS handshake.
    pub async fn handle(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        buffer_pool: Option<Arc<BufferPool>>,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        shutdown: ShutdownSignal,
    ) -> Result<()> {
        let auth_deadline = limits.auth_deadline(password.is_some(), tokio::time::Instant::now());
        self.handle_until(executor, addr, buffer_pool, limits, password, shutdown, auth_deadline).await
    }

    /// [`OptimizedConnection::handle`] with the time by which the
    /// connection must have authenticated (see
    /// [`ConnectionLimits::auth_deadline`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_until(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        buffer_pool: Option<Arc<BufferPool>>,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        shutdown: ShutdownSignal,
        auth_deadline: Option<tokio::time::Instant>,
    ) -> Result<()> {
        info!("Optimized connection from: {}", addr);

        let pool = buffer_pool.unwrap_or_else(|| GLOBAL_BUFFER_POOL.clone());
        let auth = ConnectionAuth::new(password);

        let result = match self {
            OptimizedConnection::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                let order = CloseOrder::ShutdownFirst;
                Self::serve_with(reader, writer, &executor, &addr, &pool, limits, auth, shutdown, order, auth_deadline).await
            }
            OptimizedConnection::Tls(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                let order = CloseOrder::DiscardFirst;
                Self::serve_with(reader, writer, &executor, &addr, &pool, limits, auth, shutdown, order, auth_deadline).await
            }
            #[cfg(unix)]
            OptimizedConnection::Unix(stream) => {
                let (reader, writer) = stream.into_split();
                let order = CloseOrder::ShutdownFirst;
                Self::serve_with(reader, writer, &executor, &addr, &pool, limits, auth, shutdown, order, auth_deadline).await
            }
        };
        if let Ok(end) = &result {
            end.log(&addr, &limits);
        }

        info!("Optimized connection closed: {}", addr);
        result.map(|_| ())
    }

    /// Read requests and answer them in batches.
    ///
    /// Each request is answered in the protocol it arrived in: a RESP
    /// request (first byte `*`) gets a RESP2 reply, anything else is a line
    /// and gets the line protocol's text reply. One batch may mix both.
    ///
    /// Requests that arrived together (a pipelining client) are executed and
    /// answered with a single write. The batch is flushed as soon as no more
    /// input is already buffered, so a client that sends one command and waits
    /// for its reply is answered immediately.
    ///
    /// `shutdown` is observed only when the next read would have to wait for
    /// the socket: complete requests already in the read buffer are still
    /// executed and answered (at most one 64 KiB buffer of them), then the
    /// connection closes without reading further. Executing a batch and
    /// writing its replies are never interrupted by it.
    ///
    /// `auth` is consulted for each request as the batch is executed, in
    /// order, so an `AUTH` takes effect for the requests behind it in the
    /// same batch and not for the ones ahead of it. After `QUIT` or too many
    /// failed `AUTH` attempts the rest of the batch is dropped unexecuted
    /// and the connection closes.
    ///
    /// A connection that has not authenticated is not batched: each request
    /// is answered before the next is read, so the reduced RESP size limits
    /// of an unauthenticated connection stop applying to the requests that
    /// follow a successful `AUTH`, even when they arrived with it.
    ///
    /// A line that belongs to an HTTP request
    /// ([`is_http_line`](crate::connection::is_http_line)) ends the
    /// connection: the requests read before it are answered, the line is
    /// not, and nothing that arrived with it or after it is executed.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn serve<R, W>(
        reader: R,
        writer: W,
        executor: &CommandExecutor,
        addr: &str,
        buffer_pool: &BufferPool,
        limits: ConnectionLimits,
        auth: ConnectionAuth,
        shutdown: ShutdownSignal,
    ) -> Result<ServeEnd>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let order = CloseOrder::ShutdownFirst;
        Self::serve_with(reader, writer, executor, addr, buffer_pool, limits, auth, shutdown, order, None).await
    }

    /// [`OptimizedConnection::serve`] for a stream that is closed in
    /// `close_order` after an error reply (see [`close_after_error`]), and
    /// that is closed at `auth_deadline` if it has not authenticated by
    /// then.
    #[allow(clippy::too_many_arguments)]
    async fn serve_with<R, W>(
        reader: R,
        mut writer: W,
        executor: &CommandExecutor,
        addr: &str,
        buffer_pool: &BufferPool,
        limits: ConnectionLimits,
        auth: ConnectionAuth,
        mut shutdown: ShutdownSignal,
        close_order: CloseOrder,
        auth_deadline: Option<tokio::time::Instant>,
    ) -> Result<ServeEnd>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        // Dropped when this returns: a transaction that was being queued
        // is never run, and the watched keys are forgotten.
        let mut auth = Session::new(auth, &limits);
        let mut reader = BufReader::with_capacity(64 * 1024, Prefetch::new(reader));
        let mut pipeline: Vec<Queued> = Vec::with_capacity(MAX_PIPELINE_DEPTH);
        let mut response_buffer = buffer_pool.get(4096).await;
        let mut requests = RequestReader::new();
        let idle_timeout = limits.idle_timeout.unwrap_or(READ_TIMEOUT);
        let mut rejected = false;
        let mut end = ServeEnd::Closed;
        // Whether the read buffer is known to start with a request that can
        // be decoded without waiting for the socket.
        let mut request_buffered = false;

        loop {
            // A complete request that is already buffered is part of what
            // the client was promised an answer to, so shutdown is not
            // checked before reading it. Dropping the read when shutdown
            // wins loses at most a partly received request, which was never
            // executed.
            let authenticated = auth.is_authenticated();
            let read = tokio::select! {
                biased;
                _ = shutdown.triggered(), if !request_buffered => {
                    info!("Closing connection {} for shutdown", addr);
                    break;
                }
                // Looked at before every request, so a peer that keeps
                // sending requests that are refused is closed on time too.
                // Nothing is queued then: a connection that has not
                // authenticated is answered request by request.
                _ = auth_deadline_passed(auth_deadline, authenticated) => {
                    executor.metrics().auth_timed_out();
                    end = ServeEnd::AuthTimeout;
                    break;
                }
                read = timeout(
                    idle_timeout,
                    requests.read(&mut reader, &limits, authenticated),
                ) => read,
            };
            match read {
                Ok(Ok(Incoming::Eof)) => break,
                Ok(Ok(Incoming::LineTooLong)) => {
                    // Answer what was queued, report the error, then close:
                    // the rest of the over-long line is unread.
                    pipeline.push(Queued::Line(Err(DiskDBError::Protocol(format!(
                        "line exceeds {} bytes",
                        line_limit(&limits, authenticated)
                    )))));
                    rejected = true;
                    break;
                }
                Ok(Ok(Incoming::RespError(message))) => {
                    // Likewise: the framing is lost.
                    pipeline.push(Queued::RespProtocolError(message));
                    rejected = true;
                    break;
                }
                Ok(Ok(Incoming::Line)) if is_http_line(requests.line()) => {
                    // The requests read before it are answered below; the
                    // line is not, and whatever else has arrived (the
                    // other headers, the body) is discarded unread.
                    executor.metrics().http_request_rejected();
                    end = ServeEnd::Http;
                    rejected = true;
                    break;
                }
                Ok(Ok(Incoming::Line)) => {
                    if let Some(request) = parse_line(requests.line()) {
                        pipeline.push(Queued::Line(request));
                    }
                }
                Ok(Ok(Incoming::Resp(args))) => pipeline.push(Queued::Resp(Request::from_resp_args(args))),
                // `*0`: nothing to answer.
                Ok(Ok(Incoming::RespEmpty)) => {}
                Ok(Err(e)) => {
                    error!("Read error from {}: {}", addr, e);
                    break;
                }
                Err(_) => {
                    info!("Closing idle connection {}", addr);
                    break;
                }
            }

            // Keep batching only while authenticated: see above.
            let more_buffered =
                authenticated && resp::request_buffered(reader.buffer(), &resp_limits(&limits, true));
            if !pipeline.is_empty() && (pipeline.len() >= MAX_PIPELINE_DEPTH || !more_buffered) {
                let close = Self::process_pipeline(
                    &mut pipeline,
                    executor,
                    &mut auth,
                    response_buffer.as_mut(),
                    &mut writer,
                    reader.get_mut(),
                    &limits,
                )
                .await?;
                if close {
                    info!("Closing connection {} after QUIT or too many failed AUTH attempts", addr);
                    rejected = true;
                    break;
                }
            }
            request_buffered = if authenticated {
                more_buffered
            } else {
                // The batch above may have authenticated the connection.
                resp::request_buffered(reader.buffer(), &resp_limits(&limits, auth.is_authenticated()))
            };
        }

        // Answer anything still queued (e.g. the report of an over-long line).
        if !pipeline.is_empty() {
            let close =
                Self::process_pipeline(
                    &mut pipeline,
                    executor,
                    &mut auth,
                    response_buffer.as_mut(),
                    &mut writer,
                    reader.get_mut(),
                    &limits,
                )
                .await?;
            rejected |= close;
        }

        if rejected {
            close_after_error(&mut reader, &mut writer, close_order).await;
        }

        Ok(end)
    }

    /// Execute the queued requests in order and write their replies at once.
    ///
    /// Returns `true` when the connection must be closed: a request was
    /// `QUIT` or exhausted the failed `AUTH` attempts. The requests queued
    /// behind it are dropped without being executed or answered.
    ///
    /// While the replies wait for room in the socket, input is taken in
    /// from `input` (see [`Prefetch`]), so that a client that is still
    /// sending its pipeline is not left waiting for a server that waits for
    /// it.
    #[allow(clippy::too_many_arguments)]
    async fn process_pipeline<W, R>(
        pipeline: &mut Vec<Queued>,
        executor: &CommandExecutor,
        auth: &mut Session,
        response_buffer: &mut BytesMut,
        writer: &mut W,
        input: &mut Prefetch<R>,
        limits: &ConnectionLimits,
    ) -> Result<bool>
    where
        W: AsyncWrite + Unpin,
        R: AsyncRead + Unpin,
    {
        response_buffer.clear();
        let mut count = 0;
        let mut close = false;

        // Execute every request in order and collect the replies. The
        // authentication state is evaluated per request, so it reflects the
        // requests ahead of each one in this batch.
        for queued in pipeline.drain(..) {
            let close_after = match queued {
                Queued::Line(request) => {
                    let answer = auth.run(request, executor).await;
                    response_buffer.put(answer.response.to_string().as_bytes());
                    answer.close
                }
                Queued::Resp(request) => {
                    let answer = auth.run(request, executor).await;
                    resp::encode_reply(&answer.response, &answer.shapes, response_buffer);
                    answer.close
                }
                Queued::RespProtocolError(message) => {
                    resp::encode_error(&resp_protocol_error(&message), response_buffer);
                    true
                }
            };
            count += 1;
            if close_after {
                close = true;
                break;
            }
        }
        // Empty unless the loop stopped early.
        pipeline.clear();

        // Write all replies at once, with a timeout.
        let read_ahead = read_ahead_limit(limits, auth.is_authenticated());
        match timeout(WRITE_TIMEOUT, write_all_reading(writer, response_buffer, input, read_ahead)).await {
            Ok(Ok(_)) => {
                trace!("Sent {} responses in batch", count);
                Ok(close)
            }
            Ok(Err(e)) => {
                error!("Write error: {}", e);
                Err(e.into())
            }
            Err(_) => {
                error!("Write timeout");
                Err(DiskDBError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Write timeout",
                )))
            }
        }
    }
}

/// Create an optimized TCP listener
pub async fn create_optimized_listener(addr: &str) -> Result<tokio::net::TcpListener> {
    let addr: SocketAddr = addr.parse()
        .map_err(|e| DiskDBError::Config(format!("Invalid address: {}", e)))?;
    
    // Create socket with custom options
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    
    // Set socket options before binding
    socket.set_reuse_address(true)?;
    
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    
    // Set socket buffer sizes
    let _ = socket.set_recv_buffer_size(256 * 1024);
    let _ = socket.set_send_buffer_size(256 * 1024);
    
    // Bind and listen
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    
    // Convert to tokio TcpListener
    socket.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(socket.into())?;
    
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shutdown::{self, DataThenShutdown};
    use crate::storage::rocksdb_storage::RocksDBStorage;
    use crate::storage::Storage;

    /// Only reached if the loop never observes the shutdown.
    const DEADLINE: Duration = Duration::from_secs(60);

    fn executor() -> (tempfile::TempDir, Arc<dyn Storage>, CommandExecutor) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        (dir, storage, executor)
    }

    #[tokio::test]
    async fn shutdown_closes_an_idle_connection() {
        let (_dir, _storage, executor) = executor();
        let (trigger, signal) = shutdown::channel();
        // A client that never sends anything.
        let reader = DataThenShutdown { data: None, trigger: shutdown::channel().0 };
        let mut output = Vec::new();
        trigger.trigger();

        let serve = OptimizedConnection::serve(
            reader,
            &mut output,
            &executor,
            "test",
            &GLOBAL_BUFFER_POOL,
            ConnectionLimits::default(),
            ConnectionAuth::open(),
            signal,
        );
        timeout(DEADLINE, serve)
            .await
            .expect("an idle connection did not close on shutdown")
            .unwrap();
        assert!(output.is_empty());
    }

    /// Every complete request that reached the server before shutdown is
    /// answered, across more than one batch, and a partly received line is
    /// dropped without being executed.
    #[tokio::test]
    async fn shutdown_answers_every_request_already_received() {
        const REQUESTS: usize = MAX_PIPELINE_DEPTH * 2 + 50;

        let (_dir, storage, executor) = executor();
        let (trigger, signal) = shutdown::channel();
        let mut data = Vec::new();
        for i in 0..REQUESTS {
            data.extend_from_slice(format!("SET key:{} value:{}\n", i, i).as_bytes());
        }
        data.extend_from_slice(b"SET partial x");
        // Shutdown fires in the same read that delivers the whole pipeline.
        let reader = DataThenShutdown { data: Some(data), trigger };
        let mut output = Vec::new();

        let serve = OptimizedConnection::serve(
            reader,
            &mut output,
            &executor,
            "test",
            &GLOBAL_BUFFER_POOL,
            ConnectionLimits::default(),
            ConnectionAuth::open(),
            signal,
        );
        timeout(DEADLINE, serve)
            .await
            .expect("the connection did not close on shutdown")
            .unwrap();

        assert_eq!(output, "OK\n".repeat(REQUESTS).into_bytes());
        for i in 0..REQUESTS {
            assert!(storage.get(&format!("key:{}", i)).await.unwrap().is_some(), "key:{} is missing", i);
        }
        assert!(storage.get("partial").await.unwrap().is_none(), "an incomplete line was executed");
    }

    async fn serve_input(input: &[u8], auth: ConnectionAuth) -> (Arc<dyn Storage>, String) {
        let (_dir, storage, executor) = executor();
        let (_trigger, signal) = shutdown::channel();
        let mut output = Vec::new();
        let serve = OptimizedConnection::serve(
            input,
            &mut output,
            &executor,
            "test",
            &GLOBAL_BUFFER_POOL,
            ConnectionLimits::default(),
            auth,
            signal,
        );
        timeout(DEADLINE, serve).await.expect("the connection did not close at end of input").unwrap();
        (storage, String::from_utf8(output).unwrap())
    }

    async fn serve_bytes(input: &[u8], auth: ConnectionAuth) -> (Arc<dyn Storage>, Vec<u8>) {
        let (_dir, storage, executor) = executor();
        let (_trigger, signal) = shutdown::channel();
        let mut output = Vec::new();
        let serve = OptimizedConnection::serve(
            input,
            &mut output,
            &executor,
            "test",
            &GLOBAL_BUFFER_POOL,
            ConnectionLimits::default(),
            auth,
            signal,
        );
        timeout(DEADLINE, serve).await.expect("the connection did not close at end of input").unwrap();
        (storage, output)
    }

    fn resp_request(args: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        resp::encode_request(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(), &mut out);
        out
    }

    /// Every complete RESP request that reached the server before shutdown
    /// is answered, across more than one batch, and a partly received one
    /// is dropped without being executed.
    #[tokio::test]
    async fn shutdown_answers_every_resp_request_already_received() {
        const REQUESTS: usize = MAX_PIPELINE_DEPTH * 2 + 50;

        let (_dir, storage, executor) = executor();
        let (trigger, signal) = shutdown::channel();
        let mut data = Vec::new();
        for i in 0..REQUESTS {
            // Values with line breaks: a newline in the buffer does not
            // mean a complete request.
            data.extend_from_slice(&resp_request(&["SET", &format!("key:{}", i), "two\nlines\n"]));
        }
        let partial = resp_request(&["SET", "partial", "one\ntwo\nthree"]);
        data.extend_from_slice(&partial[..partial.len() - 3]);
        let reader = DataThenShutdown { data: Some(data), trigger };
        let mut output = Vec::new();

        let serve = OptimizedConnection::serve(
            reader,
            &mut output,
            &executor,
            "test",
            &GLOBAL_BUFFER_POOL,
            ConnectionLimits::default(),
            ConnectionAuth::open(),
            signal,
        );
        timeout(DEADLINE, serve)
            .await
            .expect("the connection did not close on shutdown")
            .unwrap();

        assert_eq!(output, "+OK\r\n".repeat(REQUESTS).into_bytes());
        for i in 0..REQUESTS {
            assert!(storage.get(&format!("key:{}", i)).await.unwrap().is_some(), "key:{} is missing", i);
        }
        assert!(storage.get("partial").await.unwrap().is_none(), "an incomplete request was executed");
    }

    #[tokio::test]
    async fn a_batch_mixes_both_protocols_and_answers_each_in_kind() {
        let mut input = b"SET a 1\n".to_vec();
        input.extend_from_slice(&resp_request(&["SET", "b", "x y"]));
        input.extend_from_slice(b"GET b\n");
        input.extend_from_slice(&resp_request(&["GET", "a"]));
        input.extend_from_slice(&resp_request(&["TYPE", "a"]));
        input.extend_from_slice(b"*0\r\n\r\nGET none\n");
        let (_storage, output) = serve_bytes(&input, ConnectionAuth::open()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "OK\n+OK\r\nx y\n$1\r\n1\r\n+string\r\n(nil)\n");
    }

    #[tokio::test]
    async fn malformed_resp_ends_the_batch_after_answering_what_came_before() {
        let mut input = resp_request(&["SET", "a", "1"]);
        input.extend_from_slice(b"*1\r\n$x\r\nSET late 1\n");
        let (storage, output) = serve_bytes(&input, ConnectionAuth::open()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "+OK\r\n-ERR Protocol error: invalid bulk length\r\n");
        assert!(storage.get("a").await.unwrap().is_some());
        assert!(storage.get("late").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn quit_ends_the_batch() {
        let mut input = resp_request(&["SET", "a", "1"]);
        input.extend_from_slice(&resp_request(&["QUIT"]));
        input.extend_from_slice(&resp_request(&["SET", "late", "1"]));
        let (storage, output) = serve_bytes(&input, ConnectionAuth::open()).await;
        assert_eq!(output, b"+OK\r\n+OK\r\n");
        assert!(storage.get("late").await.unwrap().is_none());
    }

    /// AUTH and a request over the unauthenticated limits arrive together:
    /// the limits in force are those after the AUTH.
    #[tokio::test]
    async fn resp_auth_takes_effect_in_the_middle_of_a_batch() {
        let mut rpush = vec!["RPUSH", "l"];
        rpush.extend(std::iter::repeat("x").take(20));
        let mut input = resp_request(&["SET", "before", "1"]);
        input.extend_from_slice(&resp_request(&["AUTH", "pw"]));
        input.extend_from_slice(&resp_request(&rpush));
        input.extend_from_slice(&resp_request(&["SET", "after", "2"]));
        let (storage, output) = serve_bytes(&input, password_auth()).await;
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "-NOAUTH Authentication required.\r\n+OK\r\n:20\r\n+OK\r\n"
        );
        assert!(storage.get("before").await.unwrap().is_none(), "a request ahead of AUTH was executed");
        assert!(storage.get("after").await.unwrap().is_some());

        // Without the AUTH the same request is refused by the reduced limits.
        let (storage, output) = serve_bytes(&resp_request(&rpush), password_auth()).await;
        assert_eq!(String::from_utf8(output).unwrap(), "-ERR Protocol error: unauthenticated multibulk length\r\n");
        assert!(storage.get("l").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_rest_of_a_resp_batch_is_dropped_after_too_many_failed_attempts() {
        let mut input = resp_request(&["AUTH", "no"]).repeat(crate::auth::MAX_AUTH_FAILURES as usize);
        input.extend_from_slice(&resp_request(&["AUTH", "pw"]));
        input.extend_from_slice(&resp_request(&["SET", "late", "1"]));
        let (storage, output) = serve_bytes(&input, password_auth()).await;
        let wrong = "-WRONGPASS invalid username-password pair or user is disabled.\r\n";
        assert_eq!(String::from_utf8(output).unwrap(), wrong.repeat(crate::auth::MAX_AUTH_FAILURES as usize));
        assert!(storage.get("late").await.unwrap().is_none(), "a request behind the lockout was executed");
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

    /// The requests ahead of an HTTP line are answered; the line is not,
    /// and nothing behind it runs, although all of it arrived at once.
    #[tokio::test]
    async fn an_http_request_ends_the_batch_and_its_body_is_not_run() {
        let (_dir, storage, executor) = executor();
        let post: &[u8] = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 28\r\n\r\nSET victim pwned\nBACKUP web\n";
        for (prefix, auth, expected) in [
            (&b""[..], ConnectionAuth::open(), &b""[..]),
            (b"", password_auth(), b""),
            (b"SET before 1\n", ConnectionAuth::open(), b"OK\n"),
            (b"GET / HTTP/1.1\r\n", ConnectionAuth::open(), b""),
        ] {
            let input = [prefix, post].concat();
            let (_trigger, signal) = shutdown::channel();
            let mut output = Vec::new();
            let serve = OptimizedConnection::serve(
                &input[..],
                &mut output,
                &executor,
                "test",
                &GLOBAL_BUFFER_POOL,
                ConnectionLimits::default(),
                auth,
                signal,
            );
            let end = timeout(DEADLINE, serve).await.expect("the connection did not close").unwrap();
            assert_eq!(end, ServeEnd::Http);
            assert_eq!(output, expected, "{:?}", String::from_utf8_lossy(&output));
            assert!(storage.get("victim").await.unwrap().is_none());
        }
        assert!(storage.get("before").await.unwrap().is_some());
        assert_eq!(executor.metrics().rejected_http_requests(), 4);
    }

    fn password_auth() -> ConnectionAuth {
        ConnectionAuth::new(Some(Arc::new(Password::new("pw"))))
    }

    /// The whole input is one batch: the state is evaluated request by
    /// request while the batch runs.
    #[tokio::test]
    async fn auth_takes_effect_in_the_middle_of_a_batch() {
        let (storage, output) = serve_input(b"SET before 1\nAUTH pw\nSET after 2\n", password_auth()).await;
        assert_eq!(output, "ERROR: NOAUTH Authentication required.\nOK\nOK\n");
        assert!(storage.get("before").await.unwrap().is_none(), "a request ahead of AUTH was executed");
        assert!(storage.get("after").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_rest_of_a_batch_is_dropped_after_too_many_failed_attempts() {
        let mut input = b"AUTH no\n".repeat(crate::auth::MAX_AUTH_FAILURES as usize);
        input.extend_from_slice(b"AUTH pw\nSET late 1\n");
        let (storage, output) = serve_input(&input, password_auth()).await;
        let wrong = "ERROR: WRONGPASS invalid username-password pair or user is disabled.\n";
        assert_eq!(output, wrong.repeat(crate::auth::MAX_AUTH_FAILURES as usize));
        assert!(storage.get("late").await.unwrap().is_none(), "a request behind the lockout was executed");
    }
}
