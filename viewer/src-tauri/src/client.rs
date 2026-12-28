//! A small asynchronous RESP client: TCP, Unix socket and TLS transports,
//! `AUTH`, pipelining and time limits. It knows nothing about which
//! commands are allowed; that is the job of [`crate::session`].

use crate::error::{ErrorKind, Result, ViewerError};
use crate::resp::{self, Parsed, Value};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_rustls::TlsConnector;

/// Where to connect. This is also what is saved to disk, so it has no
/// password field at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// Host name or IP address; ignored when `socket` is set.
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    /// Path of a Unix domain socket. When set, TCP and TLS are not used.
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub tls: bool,
    /// PEM file with the CA (or the self-signed certificate) to trust
    /// instead of the built-in public roots.
    #[serde(default)]
    pub ca_file: Option<String>,
}

impl Endpoint {
    pub fn socket_path(&self) -> Option<&str> {
        self.socket.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn describe(&self) -> String {
        match self.socket_path() {
            Some(p) => format!("unix:{p}"),
            None => format!("{}:{}", self.host.trim(), self.port),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.socket_path().is_some() {
            return Ok(());
        }
        if self.host.trim().is_empty() {
            return Err(ViewerError::invalid("Enter a host name or a Unix socket path."));
        }
        if self.port == 0 {
            return Err(ViewerError::invalid("Enter a port between 1 and 65535."));
        }
        Ok(())
    }
}

/// Time limits of a connection.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    /// Limit for one request (or one pipeline) and all of its replies.
    pub command: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self { connect: Duration::from_secs(5), command: Duration::from_secs(15) }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One open connection. After any I/O, time-limit or protocol failure the
/// connection is marked broken and refuses further use, because requests
/// and replies can no longer be matched up.
pub struct Connection {
    stream: Box<dyn Stream>,
    buf: Vec<u8>,
    filled: usize,
    timeouts: Timeouts,
    broken: bool,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").field("broken", &self.broken).finish()
    }
}

fn connect_error(e: &io::Error, endpoint: &Endpoint) -> ViewerError {
    let at = endpoint.describe();
    match e.kind() {
        io::ErrorKind::ConnectionRefused => ViewerError::new(
            ErrorKind::Refused,
            format!("Connection refused at {at}. Is the server running and listening there?"),
        ),
        io::ErrorKind::NotFound => ViewerError::new(
            ErrorKind::Refused,
            format!("No socket file at {at}."),
        ),
        io::ErrorKind::PermissionDenied => ViewerError::new(
            ErrorKind::Refused,
            format!("Permission denied opening {at}."),
        ),
        io::ErrorKind::TimedOut => ViewerError::new(
            ErrorKind::Timeout,
            format!("Timed out connecting to {at}."),
        ),
        _ => {
            let text = e.to_string();
            if text.contains("failed to lookup address") || text.contains("nodename nor servname") {
                ViewerError::new(ErrorKind::NotFound, format!("Host not found: {}.", endpoint.host.trim()))
            } else {
                ViewerError::new(ErrorKind::Refused, format!("Could not connect to {at}: {text}"))
            }
        }
    }
}

/// Certificate check used when the user names a CA file.
///
/// The normal check runs first: the server's certificate has to chain to a
/// certificate in the file and match the host name. If that fails, the
/// certificate is still accepted when it is byte-for-byte one of the
/// certificates in the file. That covers the usual self-signed set-up,
/// where `openssl req -x509` marks the certificate as a CA and the normal
/// check then refuses it as a server certificate. Trust in that case comes
/// from the user having picked this exact certificate, so its host name
/// and dates are not checked.
#[derive(Debug)]
struct ChainOrExactCertificate {
    chain: Arc<WebPkiServerVerifier>,
    exact: Vec<CertificateDer<'static>>,
}

impl ServerCertVerifier for ChainOrExactCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Ok(v) => Ok(v),
            Err(e) => {
                if self.exact.iter().any(|c| c.as_ref() == end_entity.as_ref()) {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(e)
                }
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chain.supported_verify_schemes()
    }
}

fn tls_config(endpoint: &Endpoint) -> Result<ClientConfig> {
    // The ring provider needs no C tool chain beyond what Rust already
    // uses; rustls marks it deprecated only for lacking post-quantum key
    // exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| ViewerError::new(ErrorKind::Tls, format!("TLS set-up failed: {e}")))?;
    let Some(path) = endpoint.ca_file.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        return Ok(builder.with_root_certificates(roots).with_no_client_auth());
    };
    let pem = std::fs::read(path)
        .map_err(|e| ViewerError::new(ErrorKind::Tls, format!("Cannot read the CA file {path}: {e}")))?;
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut pem.as_slice())
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| ViewerError::new(ErrorKind::Tls, format!("The CA file {path} is not valid PEM: {e}")))?;
    if certs.is_empty() {
        return Err(ViewerError::new(ErrorKind::Tls, format!("The CA file {path} contains no certificate.")));
    }
    let mut roots = RootCertStore::empty();
    for c in &certs {
        roots.add(c.clone()).map_err(|e| {
            ViewerError::new(ErrorKind::Tls, format!("A certificate in {path} is not usable as a trust root: {e}"))
        })?;
    }
    let chain = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|e| ViewerError::new(ErrorKind::Tls, format!("The CA file {path} cannot be used: {e}")))?;
    let verifier = ChainOrExactCertificate { chain, exact: certs };
    Ok(builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

impl Connection {
    /// Opens the transport (and the TLS session when asked for). No command
    /// is sent.
    pub async fn open(endpoint: &Endpoint, timeouts: Timeouts) -> Result<Connection> {
        endpoint.validate()?;
        let at = endpoint.describe();
        let stream: Box<dyn Stream> = if let Some(path) = endpoint.socket_path() {
            #[cfg(unix)]
            {
                let s = tokio::time::timeout(timeouts.connect, tokio::net::UnixStream::connect(path))
                    .await
                    .map_err(|_| ViewerError::new(ErrorKind::Timeout, format!("Timed out connecting to {at}.")))?
                    .map_err(|e| connect_error(&e, endpoint))?;
                Box::new(s)
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                return Err(ViewerError::invalid("Unix sockets are not available on this platform."));
            }
        } else {
            let host = endpoint.host.trim().to_string();
            let tcp = tokio::time::timeout(timeouts.connect, TcpStream::connect((host.as_str(), endpoint.port)))
                .await
                .map_err(|_| ViewerError::new(ErrorKind::Timeout, format!("Timed out connecting to {at}.")))?
                .map_err(|e| connect_error(&e, endpoint))?;
            let _ = tcp.set_nodelay(true);
            if endpoint.tls {
                let config = tls_config(endpoint)?;
                let name = ServerName::try_from(host.clone()).map_err(|_| {
                    ViewerError::new(ErrorKind::Tls, format!("'{host}' is not a valid TLS server name."))
                })?;
                let connector = TlsConnector::from(Arc::new(config));
                let tls = tokio::time::timeout(timeouts.connect, connector.connect(name, tcp))
                    .await
                    .map_err(|_| {
                        ViewerError::new(
                            ErrorKind::Tls,
                            format!("The TLS handshake with {at} timed out. Is TLS enabled on the server?"),
                        )
                    })?
                    .map_err(|e| {
                        ViewerError::new(ErrorKind::Tls, format!("The TLS handshake with {at} failed: {e}"))
                    })?;
                Box::new(tls)
            } else {
                Box::new(tcp)
            }
        };
        Ok(Connection { stream, buf: vec![0; 16 * 1024], filled: 0, timeouts, broken: false })
    }

    /// Opens a connection, authenticates when a password is given, and
    /// checks with `PING` that the server answers commands.
    pub async fn connect(endpoint: &Endpoint, password: Option<&str>, timeouts: Timeouts) -> Result<Connection> {
        let mut conn = Connection::open(endpoint, timeouts).await?;
        let hint = if endpoint.tls || endpoint.socket_path().is_some() {
            ""
        } else {
            " If the server requires TLS, turn TLS on."
        };
        let describe_loss = |e: ViewerError| -> ViewerError {
            if e.is_connection_loss() {
                ViewerError::new(
                    e.kind,
                    format!("{} did not answer like a DiskDB server ({}).{hint}", endpoint.describe(), e.message),
                )
            } else {
                e
            }
        };
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            let reply = conn
                .request(&[vec![b"AUTH".to_vec(), pw.as_bytes().to_vec()]])
                .await
                .map_err(describe_loss)?;
            if let Some(Value::Error(text)) = reply.first() {
                let e = ViewerError::from_server(text);
                return Err(match e.kind {
                    ErrorKind::AuthFailed => {
                        ViewerError::new(ErrorKind::AuthFailed, "The password was not accepted.")
                    }
                    _ => ViewerError::new(
                        ErrorKind::AuthFailed,
                        format!("The server refused AUTH: {}. If it has no password, leave the field empty.", e.message),
                    ),
                });
            }
        }
        let reply = conn.request(&[vec![b"PING".to_vec()]]).await.map_err(describe_loss)?;
        match reply.first() {
            Some(Value::Error(text)) => {
                let e = ViewerError::from_server(text);
                Err(match e.kind {
                    ErrorKind::AuthRequired => {
                        ViewerError::new(ErrorKind::AuthRequired, "This server requires a password.")
                    }
                    _ => e,
                })
            }
            Some(_) => Ok(conn),
            None => Err(ViewerError::protocol("No reply to PING.")),
        }
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Sends every command in one write and reads one reply for each, in
    /// order. Error replies are returned as [`Value::Error`], not as `Err`.
    pub async fn request(&mut self, commands: &[Vec<Vec<u8>>]) -> Result<Vec<Value>> {
        if self.broken {
            return Err(ViewerError::new(ErrorKind::Disconnected, "The connection is closed."));
        }
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for c in commands {
            resp::encode_command(c, &mut out);
        }
        let limit = self.timeouts.command;
        let result = tokio::time::timeout(limit, self.exchange(&out, commands.len())).await;
        match result {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                self.broken = true;
                Err(e)
            }
            Err(_) => {
                self.broken = true;
                Err(ViewerError::new(
                    ErrorKind::Timeout,
                    format!("The server did not answer within {} seconds.", limit.as_secs()),
                ))
            }
        }
    }

    async fn exchange(&mut self, out: &[u8], expect: usize) -> Result<Vec<Value>> {
        let lost = |e: io::Error| ViewerError::new(ErrorKind::Disconnected, format!("Connection lost: {e}"));
        self.stream.write_all(out).await.map_err(lost)?;
        self.stream.flush().await.map_err(lost)?;
        let mut replies = Vec::with_capacity(expect.min(4096));
        let mut start = 0;
        while replies.len() < expect {
            match resp::parse(&self.buf[start..self.filled]) {
                Ok(Parsed::Complete(v, used)) => {
                    replies.push(v);
                    start += used;
                }
                Ok(Parsed::Incomplete(missing)) => {
                    // Drop what has been consumed, then make room.
                    if start > 0 {
                        self.buf.copy_within(start..self.filled, 0);
                        self.filled -= start;
                        start = 0;
                    }
                    let want = self.filled + missing.max(4096);
                    if self.buf.len() < want {
                        self.buf.resize(want.max(self.buf.len() * 2), 0);
                    }
                    // Read at least what the parser said is missing before
                    // looking at the buffer again.
                    let target = self.filled + missing;
                    while self.filled < target {
                        let n = self.stream.read(&mut self.buf[self.filled..]).await.map_err(lost)?;
                        if n == 0 {
                            return Err(ViewerError::new(
                                ErrorKind::Disconnected,
                                "The server closed the connection.",
                            ));
                        }
                        self.filled += n;
                    }
                }
                Err(e) => {
                    return Err(ViewerError::protocol(format!("Malformed reply from the server: {e}.")));
                }
            }
        }
        self.buf.copy_within(start..self.filled, 0);
        self.filled -= start;
        // Do not keep a huge buffer around after one large reply.
        if self.buf.len() > 1024 * 1024 && self.filled < 16 * 1024 {
            self.buf.truncate(16 * 1024);
            self.buf.shrink_to_fit();
        }
        Ok(replies)
    }
}
