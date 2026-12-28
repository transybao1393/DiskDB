//! The one error type that crosses from the back end to the web view.

use serde::Serialize;
use std::fmt;

/// What went wrong, in a form the UI can branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Nothing is listening at the address, or the socket file is missing.
    Refused,
    /// The host name could not be resolved.
    NotFound,
    /// Connecting or a command took longer than its time limit.
    Timeout,
    /// The TLS handshake failed or the CA file is unusable.
    Tls,
    /// The server wants a password and none was given.
    AuthRequired,
    /// The password was not accepted.
    AuthFailed,
    /// The connection dropped or could not be re-established.
    Disconnected,
    /// The server sent something that is not valid RESP.
    Protocol,
    /// The command is not allowed while the viewer is read-only, or is not
    /// one the viewer ever sends.
    ReadOnly,
    /// The server does not know the command.
    Unsupported,
    /// The key holds another type than the view expected.
    WrongType,
    /// The server rejected a scan cursor; the walk has to start again.
    StaleCursor,
    /// The key does not exist (any more).
    Missing,
    /// The value is larger than the size guard allows.
    TooLarge,
    /// An argument from the UI is not usable.
    Invalid,
    /// No connection has been opened yet.
    NotConnected,
    /// The server replied with an error not covered above.
    Server,
    /// A local file or the configuration directory could not be used.
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewerError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ViewerError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Invalid, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, message)
    }

    /// Classifies an error reply from the server.
    pub fn from_server(text: &str) -> Self {
        // DiskDB prefixes some replies with "ERROR: "; Redis does not.
        let t = text.strip_prefix("ERROR: ").unwrap_or(text);
        let lower = t.to_ascii_lowercase();
        let kind = if t.starts_with("NOAUTH") {
            ErrorKind::AuthRequired
        } else if t.starts_with("WRONGPASS") || lower.contains("invalid password") {
            ErrorKind::AuthFailed
        } else if t.starts_with("WRONGTYPE") {
            ErrorKind::WrongType
        } else if lower.contains("unknown command") {
            ErrorKind::Unsupported
        } else {
            ErrorKind::Server
        };
        Self::new(kind, t.to_string())
    }

    /// True when the failure means the connection is gone, so that trying
    /// again on a new connection can help.
    pub fn is_connection_loss(&self) -> bool {
        matches!(self.kind, ErrorKind::Disconnected | ErrorKind::Timeout | ErrorKind::Protocol)
    }
}

impl fmt::Display for ViewerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ViewerError {}

pub type Result<T> = std::result::Result<T, ViewerError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_server_errors() {
        let k = |s: &str| ViewerError::from_server(s).kind;
        assert_eq!(k("NOAUTH Authentication required."), ErrorKind::AuthRequired);
        assert_eq!(k("ERROR: NOAUTH Authentication required."), ErrorKind::AuthRequired);
        assert_eq!(k("WRONGPASS invalid username-password pair"), ErrorKind::AuthFailed);
        assert_eq!(k("WRONGTYPE Operation against a key"), ErrorKind::WrongType);
        assert_eq!(k("ERR unknown command 'scan'"), ErrorKind::Unsupported);
        assert_eq!(k("ERR syntax error"), ErrorKind::Server);
        assert_eq!(ViewerError::from_server("ERROR: NOAUTH x").message, "NOAUTH x");
    }
}
