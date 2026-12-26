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
}
