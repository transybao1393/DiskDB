//! A blocking connection to a DiskDB server over TCP, TLS or a Unix socket.

use crate::resp::{self, DecodeError, Value};
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// Where the server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Tcp { host: String, port: u16 },
    Unix(PathBuf),
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Tcp { host, port } if host.contains(':') => write!(f, "[{host}]:{port}"),
            Target::Tcp { host, port } => write!(f, "{host}:{port}"),
            Target::Unix(path) => write!(f, "{}", path.display()),
        }
    }
}

/// TLS settings. TLS applies to TCP only; the server's Unix socket is plain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsOptions {
    /// A PEM file with the certificate (or the CA) to trust in addition to
    /// the system's.
    pub ca_cert: Option<PathBuf>,
    /// Skip all certificate checks. The connection is encrypted but the
    /// server's identity is not verified.
    pub insecure: bool,
}

/// Everything needed to open, and reopen, a connection.
#[derive(Clone)]
pub struct ConnectOptions {
    pub target: Target,
    pub tls: Option<TlsOptions>,
    /// Sent with `AUTH` right after connecting.
    pub password: Option<String>,
    pub connect_timeout: Option<Duration>,
    /// Applies to each read and write on the socket.
    pub io_timeout: Option<Duration>,
}

impl ConnectOptions {
    pub fn new(target: Target) -> Self {
        ConnectOptions {
            target,
            tls: None,
            password: None,
            connect_timeout: Some(Duration::from_secs(5)),
            io_timeout: Some(Duration::from_secs(60)),
        }
    }
}

// The password must never be printed, not even by `{:?}`.
impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("target", &self.target)
            .field("tls", &self.tls)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .finish()
    }
}

/// What went wrong with a connection.
#[derive(Debug)]
pub enum Error {
    /// The server could not be reached.
    Connect { target: String, source: io::Error },
    /// The TLS handshake failed.
    Tls { target: String, message: String },
    /// The server refused the password, or the password could not be sent.
    Auth(String),
    /// The connection failed while sending a command or reading its reply.
    Io(io::Error),
    /// The server sent something that is not RESP2.
    Protocol(String),
    /// Options that cannot be combined or used.
    Config(String),
}

impl Error {
    /// True when the connection is gone and a new one may work.
    pub fn is_disconnect(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Connect { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Connect { target, source } => {
                write!(f, "could not connect to DiskDB at {target}: {source}")?;
                let hint = match source.kind() {
                    io::ErrorKind::ConnectionRefused => {
                        "is the server running, and is this its address? \
                         (-h HOST -p PORT, -s SOCKET or -u URL)"
                    }
                    io::ErrorKind::NotFound => {
                        "the socket file does not exist: check DISKDB_UNIX_SOCKET of the server"
                    }
                    io::ErrorKind::PermissionDenied => {
                        "the socket's file mode does not admit this user \
                         (see DISKDB_UNIX_SOCKET_PERM)"
                    }
                    io::ErrorKind::TimedOut => {
                        "no answer in time: check the address and the firewall, \
                         or raise --connect-timeout"
                    }
                    _ => return Ok(()),
                };
                write!(f, "\n  hint: {hint}")
            }
            Error::Tls { target, message } => write!(
                f,
                "TLS handshake with {target} failed: {message}\n  hint: if the server does not \
                 use TLS, drop --tls; for a self-signed certificate pass it with --cacert FILE"
            ),
            Error::Auth(message) => write!(f, "authentication failed: {message}"),
            Error::Io(e) => match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => write!(
                    f,
                    "timed out waiting for the server's reply\n  hint: a slow command needs a \
                     larger --timeout (0 = no limit); a server that requires TLS stays silent \
                     until the client uses --tls"
                ),
                io::ErrorKind::UnexpectedEof => write!(
                    f,
                    "the server closed the connection ({e})\n  hint: if the server requires \
                     TLS, add --tls; if it has an idle timeout, reconnect"
                ),
                _ => write!(f, "connection error: {e}"),
            },
            Error::Protocol(message) => write!(
                f,
                "the server's reply is not valid RESP: {message}\n  hint: check that the \
                 address is a DiskDB server and that --tls matches its setting"
            ),
            Error::Config(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        match e {
            DecodeError::Io(e) => Error::Io(e),
            DecodeError::Protocol(message) => Error::Protocol(message),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

enum Stream {
    Tcp(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

impl Stream {
    /// True when the peer has closed the socket, or sent something while no
    /// reply was expected. Never blocks.
    #[cfg(unix)]
    fn is_stale(&mut self) -> bool {
        use std::os::unix::io::AsRawFd;
        let fd = match self {
            Stream::Tcp(s) => s.as_raw_fd(),
            Stream::Tls(s) => s.get_ref().as_raw_fd(),
            Stream::Unix(s) => s.as_raw_fd(),
        };
        let mut byte = 0u8;
        // SAFETY: `fd` is an open socket owned by `self`, and the buffer is
        // one valid byte. MSG_PEEK leaves the data in place.
        let n = unsafe {
            libc::recv(
                fd,
                &mut byte as *mut u8 as *mut libc::c_void,
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            // Nothing to read is the healthy case.
            return !matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
        }
        if n == 0 {
            return true; // end of stream
        }
        match self {
            // RESP2 has no unsolicited messages: bytes on an idle plain
            // connection are not a reply to anything.
            Stream::Tcp(_) | Stream::Unix(_) => true,
            // On TLS the bytes may be a record that carries no data (a
            // session ticket) or the alert that closes the session. Let the
            // TLS layer read them, without waiting for more.
            Stream::Tls(tls) => {
                if tls.get_ref().set_nonblocking(true).is_err() {
                    return true;
                }
                let outcome = tls.read(std::slice::from_mut(&mut byte));
                let restored = tls.get_ref().set_nonblocking(false).is_ok();
                match outcome {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => !restored,
                    // Closed (Ok(0)), unexpected data, or a broken session.
                    _ => true,
                }
            }
        }
    }

    #[cfg(not(unix))]
    fn is_stale(&mut self) -> bool {
        false
    }
}

fn connect_tcp(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<TcpStream> {
    let mut last_error = None;
    for address in (host, port).to_socket_addrs()? {
        let attempt = match timeout {
            Some(limit) => TcpStream::connect_timeout(&address, limit),
            None => TcpStream::connect(address),
        };
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("'{host}' has no address"))
    }))
}

fn open_stream(options: &ConnectOptions) -> Result<Stream, Error> {
    let target_name = options.target.to_string();
    let connect_error = |source: io::Error| Error::Connect {
        target: target_name.clone(),
        source,
    };
    match &options.target {
        Target::Tcp { host, port } => {
            let tcp = connect_tcp(host, *port, options.connect_timeout).map_err(connect_error)?;
            tcp.set_nodelay(true).ok();
            tcp.set_read_timeout(options.io_timeout)
                .map_err(connect_error)?;
            tcp.set_write_timeout(options.io_timeout)
                .map_err(connect_error)?;
            let Some(tls) = &options.tls else {
                return Ok(Stream::Tcp(tcp));
            };
            let tls_error = |message: String| Error::Tls {
                target: target_name.clone(),
                message,
            };
            let mut builder = native_tls::TlsConnector::builder();
            if let Some(path) = &tls.ca_cert {
                let pem = std::fs::read(path).map_err(|e| {
                    Error::Config(format!("cannot read --cacert {}: {e}", path.display()))
                })?;
                let certificate = native_tls::Certificate::from_pem(&pem).map_err(|e| {
                    Error::Config(format!(
                        "--cacert {} is not a PEM certificate: {e}",
                        path.display()
                    ))
                })?;
                builder.add_root_certificate(certificate);
            }
            if tls.insecure {
                builder.danger_accept_invalid_certs(true);
                builder.danger_accept_invalid_hostnames(true);
            }
            let connector = builder.build().map_err(|e| tls_error(e.to_string()))?;
            // The handshake is bounded by the connect timeout, not the
            // (possibly unlimited) I/O timeout.
            if options.connect_timeout.is_some() {
                tcp.set_read_timeout(options.connect_timeout).ok();
                tcp.set_write_timeout(options.connect_timeout).ok();
            }
            let stream = connector.connect(host, tcp).map_err(|e| match e {
                native_tls::HandshakeError::Failure(e) => tls_error(e.to_string()),
                native_tls::HandshakeError::WouldBlock(_) => {
                    tls_error("the server did not complete the handshake in time".to_string())
                }
            })?;
            stream.get_ref().set_read_timeout(options.io_timeout).ok();
            stream.get_ref().set_write_timeout(options.io_timeout).ok();
            Ok(Stream::Tls(Box::new(stream)))
        }
        Target::Unix(path) => {
            if options.tls.is_some() {
                return Err(Error::Config(
                    "TLS cannot be used with a Unix socket: the server's socket is always plain"
                        .to_string(),
                ));
            }
            #[cfg(unix)]
            {
                let stream = UnixStream::connect(path).map_err(connect_error)?;
                stream
                    .set_read_timeout(options.io_timeout)
                    .map_err(connect_error)?;
                stream
                    .set_write_timeout(options.io_timeout)
                    .map_err(connect_error)?;
                Ok(Stream::Unix(stream))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Err(Error::Config(
                    "Unix sockets are not available on this platform".to_string(),
                ))
            }
        }
    }
}

/// A connection that remembers how it was opened, so it can be reopened.
pub struct Client {
    options: ConnectOptions,
    stream: Option<BufReader<Stream>>,
    /// Requests encoded and not yet written.
    pending: Vec<u8>,
}

impl Client {
    /// Connect, and authenticate when the options carry a password.
    pub fn connect(options: ConnectOptions) -> Result<Client, Error> {
        let mut client = Client {
            options,
            stream: None,
            pending: Vec::new(),
        };
        client.reconnect()?;
        Ok(client)
    }

    /// A client that is not connected yet; [`Client::reconnect`] opens it.
    pub fn disconnected(options: ConnectOptions) -> Client {
        Client {
            options,
            stream: None,
            pending: Vec::new(),
        }
    }

    pub fn options(&self) -> &ConnectOptions {
        &self.options
    }

    /// The server's address, for prompts and messages.
    pub fn target(&self) -> &Target {
        &self.options.target
    }

    /// Change the password used by the next [`Client::reconnect`].
    pub fn set_password(&mut self, password: Option<String>) {
        self.options.password = password;
    }

    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// True when the connection is known to be unusable: never opened,
    /// failed, or closed by the server while idle. Does not block. Call it
    /// only between commands, when no reply is outstanding.
    pub fn is_stale(&mut self) -> bool {
        match &mut self.stream {
            None => true,
            Some(reader) => reader.buffer().is_empty() && reader.get_mut().is_stale(),
        }
    }

    /// Drop the connection, if any.
    pub fn disconnect(&mut self) {
        self.stream = None;
        self.pending.clear();
    }

    /// Drop the current connection, open a new one and authenticate.
    pub fn reconnect(&mut self) -> Result<(), Error> {
        self.disconnect();
        let stream = open_stream(&self.options)?;
        self.stream = Some(BufReader::with_capacity(64 * 1024, stream));
        if let Some(password) = self.options.password.clone() {
            match self.command(&[b"AUTH".as_slice(), password.as_bytes()]) {
                Ok(Value::Error(message)) => {
                    self.disconnect();
                    let hint = if message.starts_with("WRONGPASS") {
                        "the password is wrong"
                    } else {
                        "the server has no password set: connect without one"
                    };
                    return Err(Error::Auth(format!("{message}\n  hint: {hint}")));
                }
                Ok(_) => {}
                Err(e) => {
                    self.disconnect();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Queue one command without sending it. See [`Client::flush`].
    pub fn queue<A: AsRef<[u8]>>(&mut self, args: &[A]) {
        resp::encode_command(args, &mut self.pending);
    }

    /// Bytes queued and not yet sent.
    pub fn queued_bytes(&self) -> usize {
        self.pending.len()
    }

    /// Send every queued command.
    pub fn flush(&mut self) -> Result<(), Error> {
        let Some(reader) = self.stream.as_mut() else {
            self.pending.clear();
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected",
            )));
        };
        let stream = reader.get_mut();
        let result = stream
            .write_all(&self.pending)
            .and_then(|()| stream.flush());
        self.pending.clear();
        if let Err(e) = result {
            self.stream = None;
            return Err(Error::Io(e));
        }
        Ok(())
    }

    /// Read one reply. After an error the connection is dropped, because the
    /// position in the stream is no longer known.
    pub fn read_reply(&mut self) -> Result<Value, Error> {
        let Some(reader) = self.stream.as_mut() else {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "not connected",
            )));
        };
        match resp::read_value(reader) {
            Ok(value) => Ok(value),
            Err(e) => {
                self.stream = None;
                Err(e.into())
            }
        }
    }

    /// Send one command and wait for its reply. An error reply from the
    /// server is `Ok(Value::Error(..))`; `Err` means the exchange failed.
    pub fn command<A: AsRef<[u8]>>(&mut self, args: &[A]) -> Result<Value, Error> {
        self.queue(args);
        self.flush()?;
        self.read_reply()
    }

    /// Send several commands in one write and read their replies in order.
    ///
    /// Keep a batch small enough that its replies fit in the socket buffers
    /// (a few hundred small commands); the requests are all written before
    /// the first reply is read.
    pub fn pipeline<A: AsRef<[u8]>>(&mut self, commands: &[Vec<A>]) -> Result<Vec<Value>, Error> {
        for command in commands {
            self.queue(command);
        }
        self.flush()?;
        commands.iter().map(|_| self.read_reply()).collect()
    }
}
