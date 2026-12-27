//! Password authentication for network connections.
//!
//! The server has one shared password ([`Config::password`](crate::Config)).
//! When it is set, every connection starts unauthenticated and must send
//! `AUTH` before any other command is executed. The state is per connection
//! and lives in [`ConnectionAuth`], which both serve loops consult for every
//! request, in the order the requests arrived.
//!
//! [`ConnectionAuth::check`] takes a decoded [`Request`] and answers with a
//! [`Response`], so it does not depend on how a request was decoded or how
//! the reply is encoded.

use crate::commands::CommandExecutor;
use crate::error::{DiskDBError, Result};
use crate::protocol::{Request, Response};
use std::fmt;
use std::sync::Arc;

/// Failed `AUTH` attempts in a row allowed on one connection. The reply to
/// the last one is followed by closing the connection. A successful `AUTH`
/// starts the count again.
pub const MAX_AUTH_FAILURES: u32 = 5;

/// The only username `AUTH <username> <password>` accepts.
pub const DEFAULT_USERNAME: &str = "default";

pub(crate) const NOAUTH: &str = "NOAUTH Authentication required.";
pub(crate) const WRONGPASS: &str = "WRONGPASS invalid username-password pair or user is disabled.";
pub(crate) const NO_PASSWORD_CONFIGURED: &str =
    "ERR AUTH called without any password configured. Are you sure your configuration is correct?";
pub(crate) const NOT_A_CONNECTION: &str =
    "ERR AUTH applies to network connections only; embedded use is not subject to the password";
/// The reply to `HELLO` with any protocol version but 2. Clients that ask
/// for RESP3 fall back to RESP2 when they see it.
pub(crate) const NOPROTO: &str = "NOPROTO unsupported protocol version: only RESP2 (HELLO 2) is supported";

/// A password. Its `Debug` output never shows the contents, and it has no
/// `Display`, so it cannot end up in a log line or an error message by
/// accident.
#[derive(Clone)]
pub struct Password(String);

impl Password {
    pub fn new(password: impl Into<String>) -> Self {
        Password(password.into())
    }

    /// The password itself. Do not log it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether `candidate` is this password.
    ///
    /// The time taken depends on the length of `candidate`, which the caller
    /// supplied, and not on the contents or length of the password: every
    /// byte of `candidate` is compared, and nothing stops at the first
    /// difference.
    pub fn matches(&self, candidate: &[u8]) -> bool {
        let secret = self.0.as_bytes();
        if secret.is_empty() {
            return false;
        }
        let mut diff = secret.len() ^ candidate.len();
        for (i, byte) in candidate.iter().enumerate() {
            diff |= usize::from(secret[i % secret.len()] ^ byte);
        }
        std::hint::black_box(diff) == 0
    }

    /// Check that the password can be used as the server password. The error
    /// never contains the password.
    ///
    /// The line protocol splits arguments on whitespace, and the C parser
    /// treats a leading quote as the start of a quoted argument, so a
    /// password containing either could never be sent by a client.
    pub fn validate(&self) -> Result<()> {
        let problem = if self.0.is_empty() {
            "is empty"
        } else if self.0.chars().any(|c| c.is_whitespace() || c.is_control()) {
            "contains whitespace or control characters, which the protocol cannot carry"
        } else if self.0.starts_with('"') || self.0.starts_with('\'') {
            "starts with a quote character, which the protocol cannot carry"
        } else {
            return Ok(());
        };
        Err(DiskDBError::Config(format!("The configured password {}", problem)))
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl From<&str> for Password {
    fn from(password: &str) -> Self {
        Password::new(password)
    }
}

impl From<String> for Password {
    fn from(password: String) -> Self {
        Password::new(password)
    }
}

/// What to do with one request on a connection.
pub(crate) enum Decision {
    /// Authenticated: hand the request to the executor.
    Execute(Request),
    /// Answer without executing anything.
    Reply(Response),
    /// Answer, then close the connection. Requests queued behind this one
    /// must not be executed or answered.
    ReplyAndClose(Response),
}

/// The authentication state of one connection.
pub(crate) struct ConnectionAuth {
    /// The server password. `None` when the server has none.
    password: Option<Arc<Password>>,
    authenticated: bool,
    failures: u32,
}

impl ConnectionAuth {
    /// The state of a new connection: authenticated only when the server has
    /// no password.
    pub(crate) fn new(password: Option<Arc<Password>>) -> Self {
        Self { authenticated: password.is_none(), password, failures: 0 }
    }

    #[cfg(test)]
    pub(crate) fn open() -> Self {
        Self::new(None)
    }

    /// Whether requests are currently executed: the server has no password,
    /// or the connection has presented it.
    pub(crate) fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// Decide what happens to the next request of the connection. Must be
    /// called once per request, in arrival order: an `AUTH` changes the
    /// answer for the requests after it.
    ///
    /// A request that could not be decoded is an `Err`. Before
    /// authentication it gets the same `NOAUTH` reply as everything else, so
    /// an unauthenticated peer learns nothing about the command set.
    ///
    /// `HELLO` with a protocol version other than 2 is answered `NOPROTO`
    /// whatever the state, so a client that asks for RESP3 can fall back
    /// before it authenticates. `HELLO ... AUTH` authenticates like `AUTH`
    /// and is then executed; a plain `HELLO` before authentication gets
    /// `NOAUTH` like every other command. `QUIT` is answered and the
    /// connection closed.
    pub(crate) fn check(&mut self, request: Result<Request>) -> Decision {
        match request {
            Ok(Request::Auth { username, password }) => self.authenticate(username.as_deref(), &password),
            Ok(Request::Hello { version: Some(version), .. }) if version != 2 => {
                Decision::Reply(Response::Error(NOPROTO.to_string()))
            }
            Ok(Request::Hello { version, auth: Some((username, password)) }) => {
                match self.authenticate(Some(&username), &password) {
                    Decision::Reply(Response::Ok) => Decision::Execute(Request::Hello { version, auth: None }),
                    refused => refused,
                }
            }
            _ if !self.authenticated => Decision::Reply(Response::Error(NOAUTH.to_string())),
            Ok(Request::Quit) => Decision::ReplyAndClose(Response::Ok),
            Ok(request) => Decision::Execute(request),
            Err(e) => Decision::Reply(Response::Error(e.to_string())),
        }
    }

    fn authenticate(&mut self, username: Option<&str>, candidate: &Password) -> Decision {
        let Some(password) = &self.password else {
            return Decision::Reply(Response::Error(NO_PASSWORD_CONFIGURED.to_string()));
        };

        // Evaluate both parts whatever the outcome of the first.
        let password_ok = password.matches(candidate.expose().as_bytes());
        let username_ok = username.is_none_or(|name| name == DEFAULT_USERNAME);
        if password_ok & username_ok {
            self.authenticated = true;
            // The limit is on failures in a row.
            self.failures = 0;
            return Decision::Reply(Response::Ok);
        }

        // A failed attempt leaves an already authenticated connection
        // authenticated, as Redis does, but still counts.
        self.failures += 1;
        let response = Response::Error(WRONGPASS.to_string());
        if self.failures >= MAX_AUTH_FAILURES {
            Decision::ReplyAndClose(response)
        } else {
            Decision::Reply(response)
        }
    }

    /// Check one request and, if it is allowed, execute it. Returns the
    /// reply and whether the connection must be closed after sending it.
    ///
    /// The executor counts what it executes. What is answered here instead
    /// is counted here: an `AUTH`, `HELLO` or `QUIT` as a call of that
    /// command, any other error reply (a request that could not be
    /// decoded, `NOAUTH`) as an error reply of no command.
    pub(crate) async fn run(&mut self, request: Result<Request>, executor: &CommandExecutor) -> (Response, bool) {
        let answered_here = match &request {
            Ok(request @ (Request::Auth { .. } | Request::Hello { .. } | Request::Quit)) => Some(request.command_id()),
            _ => None,
        };
        let (response, close) = match self.check(request) {
            Decision::Execute(request) => {
                let response = match executor.execute(request).await {
                    Ok(response) => response,
                    Err(e) => Response::Error(e.to_string()),
                };
                return (response, false);
            }
            Decision::Reply(response) => (response, false),
            Decision::ReplyAndClose(response) => (response, true),
        };
        let failed = matches!(response, Response::Error(_));
        match answered_here {
            Some(command) => executor.metrics().record_answered(command, failed),
            None if failed => executor.metrics().record_error_reply(),
            None => {}
        }
        (response, close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(password: &str) -> Request {
        Request::Auth { username: None, password: Password::new(password) }
    }

    fn auth_as(username: &str, password: &str) -> Request {
        Request::Auth { username: Some(username.to_string()), password: Password::new(password) }
    }

    fn with_password(password: &str) -> ConnectionAuth {
        ConnectionAuth::new(Some(Arc::new(Password::new(password))))
    }

    fn reply(decision: Decision) -> (Response, bool) {
        match decision {
            Decision::Execute(request) => panic!("{:?} would be executed", request),
            Decision::Reply(response) => (response, false),
            Decision::ReplyAndClose(response) => (response, true),
        }
    }

    fn error(text: &str) -> Response {
        Response::Error(text.to_string())
    }

    #[test]
    fn matches_only_the_exact_password() {
        let password = Password::new("s3cret");
        assert!(password.matches(b"s3cret"));
        for wrong in ["", "s", "s3cre", "s3cret ", "s3cretX", "S3cret", "s3cres", "s3crets3cret", "t3cret"] {
            assert!(!password.matches(wrong.as_bytes()), "{:?} was accepted", wrong);
        }
        // An empty password matches nothing, not even the empty candidate.
        assert!(!Password::new("").matches(b""));
    }

    #[test]
    fn debug_output_is_redacted() {
        let password = Password::new("hunter2-secret");
        assert_eq!(format!("{:?}", password), "<redacted>");
        assert!(!format!("{:?}", Some(Arc::new(password))).contains("hunter2"));
    }

    #[test]
    fn validation_rejects_what_the_protocol_cannot_carry_without_echoing_it() {
        assert!(Password::new("correct-horse!\"'#é").validate().is_ok());
        for bad in ["", "two words", "tab\tbed", "line\nbreak", "nul\0byte", "nb\u{a0}space", "\"quoted", "'quoted"] {
            let err = Password::new(bad).validate().expect_err(bad).to_string();
            assert!(err.contains("password"), "{}", err);
            if !bad.is_empty() {
                assert!(!err.contains(bad), "the error repeats the password: {}", err);
            }
        }
    }

    #[test]
    fn without_a_password_everything_is_allowed_and_auth_is_an_error() {
        let mut state = ConnectionAuth::new(None);
        assert!(matches!(state.check(Ok(Request::Ping)), Decision::Execute(Request::Ping)));
        assert_eq!(reply(state.check(Ok(auth("anything")))), (error(NO_PASSWORD_CONFIGURED), false));
        // Not counted as a failure: the connection is never closed for it.
        for _ in 0..MAX_AUTH_FAILURES * 2 {
            assert_eq!(reply(state.check(Ok(auth("anything")))).1, false);
        }
        assert!(matches!(state.check(Ok(Request::Ping)), Decision::Execute(Request::Ping)));
    }

    #[test]
    fn with_a_password_requests_wait_for_auth() {
        let mut state = with_password("pw");
        assert_eq!(reply(state.check(Ok(Request::Ping))), (error(NOAUTH), false));
        assert_eq!(reply(state.check(Ok(Request::Info))), (error(NOAUTH), false));
        // Undecodable input is not described before authentication.
        let undecodable = || Err(DiskDBError::InvalidCommand("NOPE".to_string()));
        assert_eq!(reply(state.check(undecodable())), (error(NOAUTH), false));

        assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
        assert_eq!(reply(state.check(Ok(Request::Ping))), (error(NOAUTH), false));

        assert_eq!(reply(state.check(Ok(auth("pw")))), (Response::Ok, false));
        assert!(matches!(state.check(Ok(Request::Ping)), Decision::Execute(Request::Ping)));
        assert_eq!(reply(state.check(undecodable())), (error("Invalid command: NOPE"), false));
    }

    #[test]
    fn the_only_username_is_default() {
        let mut state = with_password("pw");
        assert_eq!(reply(state.check(Ok(auth_as("admin", "pw")))), (error(WRONGPASS), false));
        assert_eq!(reply(state.check(Ok(auth_as("Default", "pw")))), (error(WRONGPASS), false));
        assert_eq!(reply(state.check(Ok(auth_as("default", "nope")))), (error(WRONGPASS), false));
        assert_eq!(reply(state.check(Ok(Request::Ping))), (error(NOAUTH), false));
        assert_eq!(reply(state.check(Ok(auth_as("default", "pw")))), (Response::Ok, false));
    }

    #[test]
    fn the_fifth_failure_closes_the_connection() {
        let mut state = with_password("pw");
        for _ in 1..MAX_AUTH_FAILURES {
            assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
        }
        assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), true));
    }

    fn hello(version: Option<i64>, auth: Option<(&str, &str)>) -> Request {
        Request::Hello { version, auth: auth.map(|(user, password)| (user.to_string(), Password::new(password))) }
    }

    #[test]
    fn hello_needs_authentication_unless_it_carries_auth() {
        let mut state = with_password("pw");
        assert_eq!(reply(state.check(Ok(hello(None, None)))), (error(NOAUTH), false));
        assert_eq!(reply(state.check(Ok(hello(Some(2), None)))), (error(NOAUTH), false));
        // Version 3 is refused before anything else, and is not an attempt.
        assert_eq!(reply(state.check(Ok(hello(Some(3), None)))), (error(NOPROTO), false));
        assert_eq!(reply(state.check(Ok(hello(Some(3), Some(("default", "pw")))))), (error(NOPROTO), false));
        assert!(!state.is_authenticated());

        assert_eq!(reply(state.check(Ok(hello(Some(2), Some(("default", "nope")))))), (error(WRONGPASS), false));
        assert_eq!(reply(state.check(Ok(hello(Some(2), Some(("admin", "pw")))))), (error(WRONGPASS), false));
        assert!(!state.is_authenticated());
        // On success the HELLO itself is executed, without its credentials.
        assert!(matches!(
            state.check(Ok(hello(Some(2), Some(("default", "pw"))))),
            Decision::Execute(Request::Hello { version: Some(2), auth: None })
        ));
        assert!(state.is_authenticated());
        assert!(matches!(state.check(Ok(hello(None, None))), Decision::Execute(Request::Hello { .. })));
    }

    #[test]
    fn failed_hello_auth_counts_towards_the_lockout() {
        let mut state = with_password("pw");
        for _ in 1..MAX_AUTH_FAILURES {
            assert_eq!(reply(state.check(Ok(hello(Some(2), Some(("default", "no")))))), (error(WRONGPASS), false));
        }
        assert_eq!(reply(state.check(Ok(hello(Some(2), Some(("default", "no")))))), (error(WRONGPASS), true));
    }

    #[test]
    fn quit_closes_only_an_authenticated_connection() {
        let mut state = with_password("pw");
        assert_eq!(reply(state.check(Ok(Request::Quit))), (error(NOAUTH), false));
        assert_eq!(reply(state.check(Ok(auth("pw")))), (Response::Ok, false));
        assert_eq!(reply(state.check(Ok(Request::Quit))), (Response::Ok, true));
        assert_eq!(reply(ConnectionAuth::new(None).check(Ok(Request::Quit))), (Response::Ok, true));
    }

    #[test]
    fn hello_auth_without_a_configured_password_is_an_error() {
        let mut state = ConnectionAuth::new(None);
        assert_eq!(
            reply(state.check(Ok(hello(Some(2), Some(("default", "x")))))),
            (error(NO_PASSWORD_CONFIGURED), false)
        );
        assert!(matches!(state.check(Ok(hello(Some(2), None))), Decision::Execute(Request::Hello { .. })));
    }

    #[test]
    fn failures_after_a_success_keep_the_connection_authenticated_but_count() {
        let mut state = with_password("pw");
        assert_eq!(reply(state.check(Ok(auth("pw")))), (Response::Ok, false));
        for _ in 1..MAX_AUTH_FAILURES {
            assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
            assert!(matches!(state.check(Ok(Request::Ping)), Decision::Execute(Request::Ping)));
        }
        assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), true));
    }

    /// The limit is on failures in a row: a success starts the count again,
    /// so a connection that mistypes now and then is not closed in the end.
    #[test]
    fn a_success_resets_the_failure_count() {
        let mut state = with_password("pw");
        for _ in 0..3 {
            for _ in 1..MAX_AUTH_FAILURES {
                assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
            }
            assert_eq!(reply(state.check(Ok(auth("pw")))), (Response::Ok, false));
        }
        // And HELLO ... AUTH resets it like AUTH does.
        for _ in 1..MAX_AUTH_FAILURES {
            assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
        }
        assert!(matches!(
            state.check(Ok(hello(Some(2), Some(("default", "pw"))))),
            Decision::Execute(Request::Hello { .. })
        ));
        for _ in 1..MAX_AUTH_FAILURES {
            assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), false));
        }
        assert_eq!(reply(state.check(Ok(auth("nope")))), (error(WRONGPASS), true));
    }
}
