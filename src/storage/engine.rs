//! The seam between command execution and a storage format.
//!
//! A [`Storage`](super::Storage) whose on-disk format has its own way of
//! running commands returns a [`CommandEngine`] from
//! [`Storage::command_engine`](super::Storage::command_engine), and
//! [`CommandExecutor`](crate::commands::CommandExecutor) hands every request
//! to it. A storage that returns `None`, which is the default and what a
//! format-1 database does, has its commands run by the executor's built-in
//! code on top of `Storage::get` and `Storage::set`.

use crate::clock::Clock;
use crate::error::Result;
use crate::protocol::{Request, Response};
use async_trait::async_trait;

/// What the executor passes to an engine along with each request.
#[derive(Clone, Copy)]
pub struct EngineContext<'a> {
    /// The executor's clock. An engine must take the time from here and
    /// never from the system, so that every engine driven by one clock sees
    /// the same time.
    pub clock: &'a dyn Clock,
}

/// What one step of a walk over the keys found, for the expiry sweeper.
/// See [`CommandEngine::expired_keys`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpiredScan {
    /// The keys whose value had expired when the walk read them.
    pub expired: Vec<String>,
    /// How many keys the step looked at.
    pub scanned: u64,
    /// How many of them have an expiry time, passed or not.
    pub with_expiry: u64,
    /// Where the next step begins: after this key. `None` when the step
    /// reached the last key, so that the next one begins at the first.
    pub next: Option<Vec<u8>>,
}

/// Runs requests against one storage format.
#[async_trait]
pub trait CommandEngine: Send + Sync {
    /// Run one request and return its reply.
    ///
    /// The executor calls this with the key locks for the request's write
    /// keys already held, and holds them until the returned future
    /// completes, so a command that reads a value, changes it and writes it
    /// back cannot interleave with another write command on the same key.
    /// Read commands hold no lock.
    ///
    /// An `Err` and an `Ok(Response::Error(..))` with the same text reach a
    /// client as the same reply.
    async fn execute(&self, request: Request, context: EngineContext<'_>) -> Result<Response>;

    /// Look at the next `budget` keys after the key `after` (from the
    /// first key for `None`) and return those that have expired at
    /// `now_ms`. Nothing is removed. An engine without key expiry keeps
    /// this default, which finds nothing.
    async fn expired_keys(&self, _after: Option<Vec<u8>>, _budget: usize, _now_ms: u64) -> Result<ExpiredScan> {
        Ok(ExpiredScan::default())
    }

    /// Remove the value at `key` if it has expired at `now_ms`, as `DEL`
    /// would remove it. True if it was removed. The caller holds the lock
    /// of `key`, as for a write command.
    async fn remove_if_expired(&self, _key: &str, _now_ms: u64) -> Result<bool> {
        Ok(false)
    }

    /// A number that changes whenever a write stores an expiry time. The
    /// sweeper stops walking a database in which a whole walk found no key
    /// with an expiry time, until this changes.
    fn expiry_generation(&self) -> u64 {
        0
    }

    /// True if an expired value lies at `key` at `now_ms`: one that every
    /// command treats as absent and that has not been removed yet. `WATCH`
    /// uses it to notice a watched key that expired.
    fn holds_expired(&self, _key: &str, _now_ms: u64) -> Result<bool> {
        Ok(false)
    }

    /// Begin a transaction in which every command sees `now_ms` as the
    /// time. `None` if the engine has no transactions.
    ///
    /// The caller must keep every other command, and everything else that
    /// writes through this engine, from running until the transaction is
    /// committed or dropped: the executor holds its world lock exclusively.
    fn begin_transaction(&self, _now_ms: u64) -> Option<Box<dyn EngineTransaction + '_>> {
        None
    }
}

/// The commands of one `EXEC`, run one after the other, each seeing what
/// the ones before it did, and written together.
#[async_trait]
pub trait EngineTransaction: Send {
    /// Run one command and return its reply. Nothing is written yet.
    ///
    /// An `Err` of [`DiskDBError::Command`](crate::error::DiskDBError::Command),
    /// `Protocol` or `InvalidCommand` is the command's own error reply and
    /// leaves the transaction as it was; any other `Err` means the
    /// transaction cannot go on and must be dropped.
    fn execute(&mut self, request: Request) -> Result<Response>;

    /// The number of keys that hold a value, counting what the commands
    /// run so far did, for `DBSIZE`.
    fn key_count(&mut self) -> Result<u64>;

    /// Write the changes of every command run, atomically: after a crash
    /// either all of them are there or none is. Dropping the transaction
    /// instead writes nothing.
    async fn commit(self: Box<Self>) -> Result<()>;
}
