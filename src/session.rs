//! What one connection remembers between its requests: whether it has
//! authenticated ([`ConnectionAuth`]), the transaction it is queueing, and
//! the keys it watches.
//!
//! Both serve loops hand every request of a connection to
//! [`Session::run`], in the order the requests arrived, and write the reply
//! it returns. A session does not depend on how a request was decoded or
//! how the reply is encoded, so a transaction works the same on both
//! servers, over TCP, TLS and the Unix socket, and in both protocols.
//!
//! # Transactions
//!
//! After `MULTI` the connection's commands are not run: each is checked as
//! far as it can be without running it (it must be a known command with
//! arguments that parse, and one that may run inside a transaction), kept,
//! and answered `QUEUED`. `EXEC` runs the kept commands as one transaction
//! ([`CommandExecutor::transaction`]) and answers with the reply of each;
//! `DISCARD` drops them.
//!
//! A command that could not be queued is answered with its error, and the
//! transaction is then spoilt: its `EXEC` runs nothing and answers
//! `EXECABORT`. The queue is bounded in commands and in bytes
//! ([`ConnectionLimits`]); the command that would pass a bound is refused
//! and spoils the transaction the same way, and a spoilt transaction keeps
//! nothing more.
//!
//! When the connection closes, the session is dropped: the queued commands
//! are never run and the watched keys are forgotten.

use crate::auth::ConnectionAuth;
use crate::commands::{CommandExecutor, TransactionOutcome, Watch, NOT_IN_A_TRANSACTION, TRANSACTIONS_NEED_FORMAT2};
use crate::config::{ConnectionLimits, QUEUED_COMMAND_OVERHEAD_BYTES};
use crate::error::Result;
use crate::metrics::Metrics;
use crate::protocol::{ArgSink, Request, Response, EXEC_COMMAND_ID};
use crate::resp::{ReplyShape, ReplyShapes};
use std::sync::Arc;

const NESTED_MULTI: &str = "ERR MULTI calls can not be nested";
const EXEC_WITHOUT_MULTI: &str = "ERR EXEC without MULTI";
const DISCARD_WITHOUT_MULTI: &str = "ERR DISCARD without MULTI";
const WATCH_INSIDE_MULTI: &str = "ERR WATCH inside MULTI is not allowed";
const EXECABORT: &str = "EXECABORT Transaction discarded because of previous errors.";

/// The reply to one request, and what to do after sending it.
pub(crate) struct Reply {
    pub(crate) response: Response,
    /// How the reply is encoded in RESP.
    pub(crate) shapes: ReplyShapes,
    /// Close the connection after sending the reply. Requests queued
    /// behind this one must not be executed or answered.
    pub(crate) close: bool,
}

impl Reply {
    fn plain(response: Response) -> Reply {
        Reply { response, shapes: ReplyShapes::One(ReplyShape::Plain), close: false }
    }

    fn error(message: &str) -> Reply {
        Reply::plain(Response::Error(message.to_string()))
    }
}

/// The commands a connection has sent since `MULTI`.
struct Queue {
    requests: Vec<Request>,
    /// What the arguments of `requests` hold, with
    /// [`QUEUED_COMMAND_OVERHEAD_BYTES`] for each.
    bytes: usize,
    /// True once a command could not be queued: `EXEC` will run nothing.
    spoilt: bool,
    /// True once `EXEC` has taken the transaction, which counts it itself.
    ended: bool,
    /// Where a transaction that is dropped unfinished is counted.
    metrics: Arc<Metrics>,
}

/// Adds up the bytes of a request's arguments.
struct ArgBytes(usize);

impl ArgSink for ArgBytes {
    fn text(&mut self, arg: &str) {
        self.0 = self.0.saturating_add(arg.len());
    }
}

/// The state of one connection.
pub(crate) struct Session {
    auth: ConnectionAuth,
    max_commands: usize,
    max_bytes: usize,
    /// `Some` between `MULTI` and the `EXEC` or `DISCARD` that ends it.
    queue: Option<Queue>,
    /// The keys the connection watches. Forgotten by `EXEC`, `DISCARD` and
    /// `UNWATCH`, and when the session is dropped.
    watch: Option<Watch>,
}

impl Session {
    pub(crate) fn new(auth: ConnectionAuth, limits: &ConnectionLimits) -> Session {
        Session {
            auth,
            max_commands: limits.max_transaction_commands,
            max_bytes: limits.max_request_bytes,
            queue: None,
            watch: None,
        }
    }

    /// See [`ConnectionAuth::is_authenticated`].
    pub(crate) fn is_authenticated(&self) -> bool {
        self.auth.is_authenticated()
    }

    /// Answer the next request of the connection. Must be called once per
    /// request, in arrival order.
    pub(crate) async fn run(&mut self, request: Result<Request>, executor: &CommandExecutor) -> Reply {
        // Before authentication nothing below applies: every request gets
        // what `ConnectionAuth` says. A transaction cannot be open, since
        // `MULTI` is refused like everything else.
        if !self.auth.is_authenticated() {
            return self.outside(request, executor).await;
        }
        if self.queue.is_some() {
            return self.inside(request, executor).await;
        }
        let metrics = executor.metrics();
        match request {
            Ok(Request::Multi) => {
                if !executor.supports_transactions() {
                    metrics.record_answered(Request::Multi.command_id(), true);
                    return Reply::error(TRANSACTIONS_NEED_FORMAT2);
                }
                metrics.record_answered(Request::Multi.command_id(), false);
                self.queue = Some(Queue { requests: Vec::new(), bytes: 0, spoilt: false, ended: false, metrics: metrics.clone() });
                Reply::plain(Response::Ok)
            }
            Ok(Request::Exec) => {
                metrics.record_answered(EXEC_COMMAND_ID, true);
                Reply::error(EXEC_WITHOUT_MULTI)
            }
            Ok(Request::Discard) => {
                metrics.record_answered(Request::Discard.command_id(), true);
                Reply::error(DISCARD_WITHOUT_MULTI)
            }
            Ok(Request::Watch { keys }) => {
                let watched = executor.watch(&mut self.watch, &keys);
                metrics.record_answered(Request::Watch { keys: Vec::new() }.command_id(), watched.is_err());
                match watched {
                    Ok(()) => Reply::plain(Response::Ok),
                    Err(error) => Reply::error(&error.to_string()),
                }
            }
            Ok(Request::Unwatch) => {
                metrics.record_answered(Request::Unwatch.command_id(), false);
                self.watch = None;
                Reply::plain(Response::Ok)
            }
            request => self.outside(request, executor).await,
        }
    }

    /// A request that is run at once, as on a connection without a
    /// transaction.
    async fn outside(&mut self, request: Result<Request>, executor: &CommandExecutor) -> Reply {
        let shape = ReplyShape::of(&request);
        let (response, close) = self.auth.run(request, executor).await;
        Reply { response, shapes: ReplyShapes::One(shape), close }
    }

    /// A request that arrives between `MULTI` and `EXEC`.
    async fn inside(&mut self, request: Result<Request>, executor: &CommandExecutor) -> Reply {
        let metrics = executor.metrics();
        let Some(queue) = &mut self.queue else {
            return self.outside(request, executor).await;
        };
        let request = match request {
            Ok(request) => request,
            // Not a command, or not its arguments.
            Err(error) => {
                queue.spoil();
                metrics.record_error_reply();
                return Reply::error(&error.to_string());
            }
        };
        match request {
            // Answered and the connection closed; the queue goes with it.
            Request::Quit => self.outside(Ok(Request::Quit), executor).await,
            Request::Multi => {
                metrics.record_answered(Request::Multi.command_id(), true);
                Reply::error(NESTED_MULTI)
            }
            Request::Watch { .. } => {
                metrics.record_answered(Request::Watch { keys: Vec::new() }.command_id(), true);
                Reply::error(WATCH_INSIDE_MULTI)
            }
            Request::Discard => {
                metrics.record_answered(Request::Discard.command_id(), false);
                // Dropping the queue counts the transaction as discarded.
                self.queue = None;
                self.watch = None;
                Reply::plain(Response::Ok)
            }
            Request::Exec => {
                let Some(mut queue) = self.queue.take() else {
                    return Reply::error(EXEC_WITHOUT_MULTI);
                };
                let requests = std::mem::take(&mut queue.requests);
                let spoilt = queue.spoilt;
                queue.ended = true;
                drop(queue);
                let watch = self.watch.take();
                if spoilt {
                    metrics.transaction_discarded_by_errors();
                    metrics.record_answered(EXEC_COMMAND_ID, true);
                    return Reply::error(EXECABORT);
                }
                let shapes: Vec<ReplyShape> = requests.iter().map(ReplyShape::of_request).collect();
                match executor.transaction(requests, watch).await {
                    Ok(TransactionOutcome::Executed(replies)) => {
                        Reply { response: Response::Array(replies), shapes: ReplyShapes::Each(shapes), close: false }
                    }
                    // The null array, as Redis answers.
                    Ok(TransactionOutcome::Aborted) => {
                        Reply { response: Response::Null, shapes: ReplyShapes::One(ReplyShape::NilArray), close: false }
                    }
                    Err(error) => Reply::error(&error.to_string()),
                }
            }
            // Per connection, and decided outside the executor: they
            // cannot run as part of a transaction. A backup is refused
            // because every client would wait for it, and so is a walk
            // over the keys (`SCAN`, `KEYS`), which would also not see
            // what the transaction has done so far.
            Request::Auth { .. }
            | Request::Hello { .. }
            | Request::Backup { .. }
            | Request::Scan { .. }
            | Request::Keys { .. } => {
                queue.spoil();
                metrics.record_error_reply();
                Reply::error(NOT_IN_A_TRANSACTION)
            }
            request => {
                if queue.spoilt {
                    // Nothing will run; nothing more is kept.
                    return Reply { response: queued(), shapes: ReplyShapes::One(ReplyShape::SimpleString), close: false };
                }
                let mut size = ArgBytes(QUEUED_COMMAND_OVERHEAD_BYTES);
                request.visit_args(true, &mut size);
                let bytes = queue.bytes.saturating_add(size.0);
                if queue.requests.len() >= self.max_commands || bytes > self.max_bytes {
                    queue.spoil();
                    metrics.record_error_reply();
                    return Reply::error(&format!(
                        "ERR the transaction is too large: a connection may queue at most {} commands \
                         (DISKDB_MAX_TRANSACTION_COMMANDS) holding at most {} bytes (DISKDB_MAX_REQUEST_BYTES) \
                         between MULTI and EXEC",
                        self.max_commands, self.max_bytes
                    ));
                }
                queue.bytes = bytes;
                queue.requests.push(request);
                Reply { response: queued(), shapes: ReplyShapes::One(ReplyShape::SimpleString), close: false }
            }
        }
    }
}

fn queued() -> Response {
    Response::String(Some("QUEUED".to_string()))
}

impl Queue {
    /// A command could not be queued: nothing will run, so nothing is kept.
    fn spoil(&mut self) {
        self.spoilt = true;
        self.requests = Vec::new();
        self.bytes = 0;
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // `DISCARD`, or the connection closed between `MULTI` and `EXEC`.
        if !self.ended {
            self.metrics.transaction_discarded();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::rocksdb_storage::RocksDBStorage;
    use crate::storage::Storage;

    fn executor() -> (tempfile::TempDir, CommandExecutor) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        (dir, CommandExecutor::new(storage))
    }

    fn request(line: &str) -> Result<Request> {
        Request::from_resp_args(line.split(' ').map(|arg| arg.as_bytes().to_vec()).collect())
    }

    async fn run(session: &mut Session, executor: &CommandExecutor, line: &str) -> Response {
        session.run(request(line), executor).await.response
    }

    fn error(message: &str) -> Response {
        Response::Error(message.to_string())
    }

    #[tokio::test]
    async fn the_queue_is_bounded_in_commands_and_in_bytes() {
        let (_dir, executor) = executor();
        let limits = ConnectionLimits { max_transaction_commands: 3, max_request_bytes: 400, ..ConnectionLimits::default() };
        let mut session = Session::new(ConnectionAuth::open(), &limits);

        // The fourth command is one too many.
        assert_eq!(run(&mut session, &executor, "MULTI").await, Response::Ok);
        for _ in 0..3 {
            assert_eq!(run(&mut session, &executor, "INCR n").await, queued());
        }
        let refused = run(&mut session, &executor, "INCR n").await;
        assert!(matches!(&refused, Response::Error(text) if text.contains("at most 3 commands")), "{:?}", refused);
        // Nothing is kept once the transaction is spoilt, and commands
        // are still answered as queued.
        assert!(session.queue.as_ref().is_some_and(|queue| queue.requests.is_empty() && queue.bytes == 0));
        assert_eq!(run(&mut session, &executor, "INCR n").await, queued());
        assert!(session.queue.as_ref().is_some_and(|queue| queue.requests.is_empty()));
        assert_eq!(run(&mut session, &executor, "EXEC").await, error(EXECABORT));
        assert_eq!(run(&mut session, &executor, "GET n").await, Response::Null);

        // Two commands whose arguments hold more than 400 bytes together.
        let big = format!("SET k {}", "v".repeat(200));
        assert_eq!(run(&mut session, &executor, "MULTI").await, Response::Ok);
        assert_eq!(run(&mut session, &executor, &big).await, queued());
        let refused = run(&mut session, &executor, &big).await;
        assert!(matches!(&refused, Response::Error(text) if text.contains("at most 400 bytes")), "{:?}", refused);
        assert_eq!(run(&mut session, &executor, "EXEC").await, error(EXECABORT));
        assert_eq!(run(&mut session, &executor, "GET k").await, Response::Null);

        let stats = executor.metrics().transaction_stats();
        assert_eq!((stats.discarded_by_errors, stats.executed, stats.discarded), (2, 0, 0));
    }

    #[tokio::test]
    async fn dropping_a_session_discards_its_queue_and_forgets_its_watches() {
        let (_dir, executor) = executor();
        let mut session = Session::new(ConnectionAuth::open(), &ConnectionLimits::default());
        assert_eq!(run(&mut session, &executor, "WATCH a b").await, Response::Ok);
        assert_eq!(run(&mut session, &executor, "MULTI").await, Response::Ok);
        assert_eq!(run(&mut session, &executor, "SET a 1").await, queued());
        assert_eq!(executor.watched_keys(), 2);
        drop(session);
        assert_eq!(executor.watched_keys(), 0);
        assert_eq!(executor.metrics().transaction_stats().discarded, 1);
        assert_eq!(executor.execute(Request::Get { key: "a".to_string() }).await.unwrap(), Response::Null);
    }
}
