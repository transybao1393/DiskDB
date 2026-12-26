use crate::commands::CommandExecutor;
use crate::config::ConnectionLimits;
use crate::connection::{close_after_error, parse_line, read_line_limited, LineRead};
use crate::error::{Result, DiskDBError};
use crate::network::buffer_pool::{BufferPool, GLOBAL_BUFFER_POOL};
use crate::protocol::{Request, Response};
use bytes::{BufMut, BytesMut};
use log::{error, info, trace};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_native_tls::TlsStream;

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PIPELINE_DEPTH: usize = 100;

pub enum OptimizedConnection {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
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
    
    /// Handle the connection with optimizations
    pub async fn handle(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        buffer_pool: Option<Arc<BufferPool>>,
        limits: ConnectionLimits,
    ) -> Result<()> {
        info!("Optimized connection from: {}", addr);

        let pool = buffer_pool.unwrap_or_else(|| GLOBAL_BUFFER_POOL.clone());

        let result = match self {
            OptimizedConnection::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                Self::serve(reader, writer, &executor, &addr, &pool, limits).await
            }
            OptimizedConnection::Tls(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                Self::serve(reader, writer, &executor, &addr, &pool, limits).await
            }
        };

        info!("Optimized connection closed: {}", addr);
        result
    }

    /// Read commands line by line and answer them in batches.
    ///
    /// Requests that arrived together (a pipelining client) are executed and
    /// answered with a single write. The batch is flushed as soon as no more
    /// input is already buffered, so a client that sends one command and waits
    /// for its reply is answered immediately.
    async fn serve<R, W>(
        reader: R,
        mut writer: W,
        executor: &CommandExecutor,
        addr: &str,
        buffer_pool: &BufferPool,
        limits: ConnectionLimits,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = BufReader::with_capacity(64 * 1024, reader);
        let mut pipeline: Vec<Result<Request>> = Vec::with_capacity(MAX_PIPELINE_DEPTH);
        let mut response_buffer = buffer_pool.get(4096).await;
        let mut line = Vec::new();
        let idle_timeout = limits.idle_timeout.unwrap_or(READ_TIMEOUT);
        let mut rejected = false;

        loop {
            let read = read_line_limited(&mut reader, &mut line, limits.max_line_bytes);
            match timeout(idle_timeout, read).await {
                Ok(Ok(LineRead::Eof)) => break,
                Ok(Ok(LineRead::TooLong)) => {
                    // Answer what was queued, report the error, then close:
                    // the rest of the over-long line is unread.
                    pipeline.push(Err(DiskDBError::Protocol(format!(
                        "line exceeds {} bytes",
                        limits.max_line_bytes
                    ))));
                    rejected = true;
                    break;
                }
                Ok(Ok(LineRead::Line)) => {
                    if let Some(request) = parse_line(&line) {
                        pipeline.push(request);
                    }

                    let more_buffered = reader.buffer().contains(&b'\n');
                    if !pipeline.is_empty()
                        && (pipeline.len() >= MAX_PIPELINE_DEPTH || !more_buffered)
                    {
                        Self::process_pipeline(
                            &mut pipeline,
                            executor,
                            response_buffer.as_mut(),
                            &mut writer,
                        )
                        .await?;
                    }
                }
                Ok(Err(e)) => {
                    error!("Read error from {}: {}", addr, e);
                    break;
                }
                Err(_) => {
                    info!("Closing idle connection {}", addr);
                    break;
                }
            }
        }

        // Answer anything still queued (e.g. a final line without a newline).
        if !pipeline.is_empty() {
            Self::process_pipeline(&mut pipeline, executor, response_buffer.as_mut(), &mut writer)
                .await?;
        }

        if rejected {
            close_after_error(&mut reader, &mut writer).await;
        }

        Ok(())
    }

    async fn process_pipeline<W>(
        pipeline: &mut Vec<Result<Request>>,
        executor: &CommandExecutor,
        response_buffer: &mut BytesMut,
        writer: &mut W,
    ) -> Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        response_buffer.clear();
        let count = pipeline.len();

        // Execute every request in order and collect the replies.
        for request in pipeline.drain(..) {
            let response = match request {
                Ok(request) => match executor.execute(request).await {
                    Ok(resp) => resp,
                    Err(e) => Response::Error(e.to_string()),
                },
                Err(e) => Response::Error(e.to_string()),
            };
            response_buffer.put(response.to_string().as_bytes());
        }

        // Write all replies at once, with a timeout.
        match timeout(WRITE_TIMEOUT, writer.write_all(response_buffer)).await {
            Ok(Ok(_)) => {
                trace!("Sent {} responses in batch", count);
                Ok(())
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