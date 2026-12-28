//! Embedded use: DiskDB inside a Rust program, without a server.
//!
//! [`Database`] opens a database directory and runs commands as function
//! calls: no socket, and with [`Database::execute`] or the typed methods no
//! protocol parsing either.
//!
//! ```
//! use diskdb::Database;
//!
//! # fn main() -> diskdb::Result<()> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("db");
//! let runtime = tokio::runtime::Runtime::new()?;
//! runtime.block_on(async {
//!     let db = Database::open(&path)?;
//!
//!     db.set("greeting", "hello").await?;
//!     assert_eq!(db.get("greeting").await?, Some("hello".to_string()));
//!     assert_eq!(db.incr("visits").await?, 1);
//!
//!     // Any command, as a client would send it.
//!     db.execute_str("RPUSH queue a b c").await?;
//!     assert_eq!(db.lrange("queue", 0, -1).await?, ["a", "b", "c"]);
//!     Ok(())
//! })
//! # }
//! ```
//!
//! # Runtime
//!
//! The methods that touch data are `async` and must run on a Tokio runtime
//! (current-thread or multi-thread): synced writes, [`Database::flush`] and
//! [`Database::backup`] use Tokio's blocking pool. From synchronous code,
//! create a runtime once and drive each call with it:
//!
//! ```
//! # fn main() -> diskdb::Result<()> {
//! # let dir = tempfile::tempdir()?;
//! # let db = diskdb::Database::open(dir.path().join("db"))?;
//! let runtime = tokio::runtime::Builder::new_current_thread().build()?;
//! runtime.block_on(db.set("key", "value"))?;
//! # Ok(())
//! # }
//! ```
//!
//! [`Database::open`] itself is synchronous and needs no runtime.
//!
//! # Errors
//!
//! Every method returns [`Result`]. A command that the server would answer
//! with an `ERROR:` line is an `Err` here, whether it failed to parse
//! ([`DiskDBError::Protocol`], or [`DiskDBError::InvalidCommand`] for an
//! unknown command name), could not be applied to the key, for example
//! because the key holds another type ([`DiskDBError::Command`]), or failed
//! in the storage engine ([`DiskDBError::Database`]). An `Ok` therefore never
//! holds [`Response::Error`]. A missing key is not an error: it is `None`,
//! `0`, `false` or an empty collection, as the command defines.
//!
//! # Sharing the database with a server
//!
//! Read-modify-write commands such as `INCR` are made atomic by locks that
//! belong to one [`CommandExecutor`]. A server started with
//! [`Database::server`] or [`Database::optimized_server`] uses this handle's
//! executor, so commands from network clients and from the embedded handle
//! are atomic with respect to each other. Do not pass [`Database::storage`]
//! to [`Server::new`]: that server would get an executor of its own, and
//! concurrent updates to one key from the two sides could be lost.
//!
//! # Closing
//!
//! The database closes when the last clone of the handle, and every server
//! created from it, has been dropped. With the default `everysec` sync mode
//! the background flusher then syncs the write-ahead log one last time, so
//! every completed write is on disk. Memtables are not flushed to table
//! files on drop; their contents are replayed from the write-ahead log at
//! the next open. Call [`Database::flush`] to force both. With
//! [`SyncMode::No`](crate::config::SyncMode::No) nothing is synced on drop.

use crate::commands::{CommandExecutor, SweepReport};
use crate::config::Config;
use crate::error::{DiskDBError, Result};
use crate::optimized_server::OptimizedServer;
use crate::protocol::{ExpireFlags, ExpireTime, Request, Response, TtlKind, TTL_NO_KEY};
use crate::server::Server;
use crate::storage::format::FormatMarker;
use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use crate::storage::Storage;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// An open database, used directly from Rust.
///
/// Cloning is cheap (one reference count) and every clone refers to the same
/// database, so a handle can be given to each task or thread that needs one.
/// See the [module documentation](self) for the runtime requirement, the
/// error design, sharing with a server and what happens on drop.
///
/// The typed methods cover the most common commands. Everything else in the
/// command set is available through [`Database::execute`] and
/// [`Database::execute_str`].
#[derive(Clone)]
pub struct Database {
    executor: Arc<CommandExecutor>,
    storage: Arc<RocksDBStorage>,
}

impl Database {
    /// Open the database in directory `path`, creating it if it does not
    /// exist, with the default [`StorageOptions`] (`everysec` sync mode).
    ///
    /// A database that is created here is in storage format 2. One that
    /// already exists opens in the format it was created in and is not
    /// converted. To create a format-1 database, use
    /// [`Database::open_with_options`] with
    /// [`StorageOptions::new_database_format`] set to 1.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_options(path, &StorageOptions::default())
    }

    /// Open the database in directory `path`, creating it if it does not
    /// exist, with explicit sync mode, cache size and backup directory.
    ///
    /// This is what the server does at startup: the storage format marker is
    /// checked (and written to a new database), and an unsupported format is
    /// refused. A directory can be open only once at a time, in this process
    /// or any other; a second open fails with [`DiskDBError::Database`].
    pub fn open_with_options<P: AsRef<Path>>(path: P, options: &StorageOptions) -> Result<Self> {
        let storage = RocksDBStorage::with_options(path, options).map_err(|e| match e {
            // RocksDB names its lock file when the directory is already open.
            DiskDBError::Database(msg) if msg.contains("LOCK:") || msg.contains("lock hold") => DiskDBError::Database(format!(
                "{} (a database directory can be open only once; is it already open in this or another process?)",
                msg
            )),
            other => other,
        })?;
        let storage = Arc::new(storage);
        Ok(Self { executor: Arc::new(CommandExecutor::new(storage.clone())), storage })
    }

    /// Run one request. Nothing is parsed.
    ///
    /// An error reply becomes an `Err`; see the [module documentation](self).
    pub async fn execute(&self, request: Request) -> Result<Response> {
        match self.executor.execute(request).await? {
            Response::Error(message) => Err(DiskDBError::Command(message)),
            response => Ok(response),
        }
    }

    /// Parse `command` as a client line (`"SET key value"`) and run it.
    ///
    /// The parser is the server's, so its rules apply: arguments are split
    /// on whitespace, and a value containing spaces is not preserved exactly
    /// (with the `c_parser` feature it is rejected unless quoted). Use
    /// [`Database::execute`] or a typed method for arbitrary values.
    pub async fn execute_str(&self, command: &str) -> Result<Response> {
        self.execute(Request::parse(command)?).await
    }

    // Strings and counters

    /// `GET`: the string at `key`, or `None` if the key does not exist.
    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        optional_string(self.execute(Request::Get { key: key.to_string() }).await?)
    }

    /// `SET`: store a string at `key`, replacing a value of any type.
    pub async fn set(&self, key: &str, value: &str) -> Result<()> {
        self.execute(Request::Set { key: key.to_string(), value: value.to_string() }).await?;
        Ok(())
    }

    /// `INCR`: add one to the integer at `key` (a missing key counts as 0)
    /// and return the new value.
    pub async fn incr(&self, key: &str) -> Result<i64> {
        self.incr_by(key, 1).await
    }

    /// `INCRBY`: add `delta`, which may be negative, to the integer at `key`
    /// and return the new value.
    pub async fn incr_by(&self, key: &str, delta: i64) -> Result<i64> {
        integer(self.execute(Request::IncrBy { key: key.to_string(), delta }).await?)
    }

    /// `APPEND`: append to the string at `key` and return its new length in
    /// bytes.
    pub async fn append(&self, key: &str, value: &str) -> Result<usize> {
        count(self.execute(Request::Append { key: key.to_string(), value: value.to_string() }).await?)
    }

    // Expiry (storage format 2 only)

    /// `PSETEX`: store a string at `key` that expires `ttl` from now. A
    /// `ttl` of less than a millisecond is an error, as a time to live of
    /// zero is in Redis.
    pub async fn set_with_ttl(&self, key: &str, value: &str, ttl: Duration) -> Result<()> {
        let millis = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        self.execute(Request::SetEx { key: key.to_string(), value: value.to_string(), time: ExpireTime::millis(millis) })
            .await?;
        Ok(())
    }

    /// `PEXPIRE`: make `key`, of any type, expire `ttl` from now. Returns
    /// whether the key exists. A `ttl` of zero deletes the key.
    pub async fn expire(&self, key: &str, ttl: Duration) -> Result<bool> {
        let millis = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        let request = Request::Expire { key: key.to_string(), time: ExpireTime::millis(millis), flags: ExpireFlags::NONE };
        Ok(integer(self.execute(request).await?)? > 0)
    }

    /// `PEXPIREAT`: make `key` expire at `unix_ms` milliseconds since 1970.
    /// Returns whether the key exists. A time that has passed deletes the
    /// key.
    pub async fn expire_at(&self, key: &str, unix_ms: u64) -> Result<bool> {
        let at = i64::try_from(unix_ms).unwrap_or(i64::MAX);
        let request = Request::Expire { key: key.to_string(), time: ExpireTime::at_millis(at), flags: ExpireFlags::NONE };
        Ok(integer(self.execute(request).await?)? > 0)
    }

    /// `PTTL`: the time `key` has left. `Ok(None)` if the key does not
    /// exist, `Ok(Some(None))` if it exists and never expires.
    pub async fn ttl(&self, key: &str) -> Result<Option<Option<Duration>>> {
        let left = integer(self.execute(Request::Ttl { key: key.to_string(), kind: TtlKind::PTtl }).await?)?;
        Ok(match left {
            TTL_NO_KEY => None,
            left if left < 0 => Some(None),
            left => Some(Some(Duration::from_millis(left as u64))),
        })
    }

    /// `PERSIST`: take the expiry time of `key` away. Returns whether it
    /// had one.
    pub async fn persist(&self, key: &str) -> Result<bool> {
        Ok(integer(self.execute(Request::Persist { key: key.to_string() }).await?)? > 0)
    }

    /// Remove expired keys from disk: look at the next `budget` keys of a
    /// walk over the database and delete those that have expired.
    ///
    /// An expired key is invisible to every command whether or not this is
    /// called; this is what gives its space back. A server does it in the
    /// background. A program that only embeds the database, and gives keys
    /// expiry times, calls this now and then: nothing else removes a key
    /// that has expired and is never written again. See
    /// [`CommandExecutor::sweep_expired`].
    pub async fn sweep_expired(&self, budget: usize) -> Result<SweepReport> {
        self.executor.sweep_expired(budget).await
    }

    // Keys

    /// `EXISTS`: whether `key` holds a value of any type.
    pub async fn exists(&self, key: &str) -> Result<bool> {
        Ok(integer(self.execute(Request::Exists { keys: vec![key.to_string()] }).await?)? > 0)
    }

    /// `DEL`: delete `key`. Returns whether it existed.
    pub async fn del(&self, key: &str) -> Result<bool> {
        Ok(integer(self.execute(Request::Del { keys: vec![key.to_string()] }).await?)? > 0)
    }

    /// `TYPE`: the name of the type stored at `key` (`"string"`, `"list"`,
    /// ...), or `None` if the key does not exist.
    pub async fn key_type(&self, key: &str) -> Result<Option<String>> {
        Ok(optional_string(self.execute(Request::Type { key: key.to_string() }).await?)?
            .filter(|name| name != "none"))
    }

    // Lists

    /// `LPUSH`: push `values` onto the head of the list, one after another,
    /// and return the new length.
    pub async fn lpush(&self, key: &str, values: &[&str]) -> Result<usize> {
        count(self.execute(Request::LPush { key: key.to_string(), values: owned(values) }).await?)
    }

    /// `RPUSH`: append `values` to the tail of the list and return the new
    /// length.
    pub async fn rpush(&self, key: &str, values: &[&str]) -> Result<usize> {
        count(self.execute(Request::RPush { key: key.to_string(), values: owned(values) }).await?)
    }

    /// `LPOP`: remove and return the head of the list.
    pub async fn lpop(&self, key: &str) -> Result<Option<String>> {
        optional_string(self.execute(Request::LPop { key: key.to_string(), count: None }).await?)
    }

    /// `LPOP key count`: remove and return up to `count` items from the
    /// head of the list, the head first. `None` if the key does not
    /// exist; an empty list of items for a count of 0.
    pub async fn lpop_count(&self, key: &str, count: usize) -> Result<Option<Vec<String>>> {
        optional_strings(self.execute(Request::LPop { key: key.to_string(), count: Some(count) }).await?)
    }

    /// `RPOP`: remove and return the tail of the list.
    pub async fn rpop(&self, key: &str) -> Result<Option<String>> {
        optional_string(self.execute(Request::RPop { key: key.to_string(), count: None }).await?)
    }

    /// `RPOP key count`: remove and return up to `count` items from the
    /// tail of the list, the last item first. `None` if the key does not
    /// exist; an empty list of items for a count of 0.
    pub async fn rpop_count(&self, key: &str, count: usize) -> Result<Option<Vec<String>>> {
        optional_strings(self.execute(Request::RPop { key: key.to_string(), count: Some(count) }).await?)
    }

    /// `LRANGE`: the elements from `start` to `stop`, both inclusive.
    /// Negative indexes count from the end, so `0, -1` is the whole list.
    pub async fn lrange(&self, key: &str, start: i64, stop: i64) -> Result<Vec<String>> {
        strings(self.execute(Request::LRange { key: key.to_string(), start, stop }).await?)
    }

    // Sets

    /// `SADD`: add `members` to the set and return how many were new.
    pub async fn sadd(&self, key: &str, members: &[&str]) -> Result<usize> {
        count(self.execute(Request::SAdd { key: key.to_string(), members: owned(members) }).await?)
    }

    /// `SMEMBERS`: every member of the set, in no particular order.
    pub async fn smembers(&self, key: &str) -> Result<Vec<String>> {
        strings(self.execute(Request::SMembers { key: key.to_string() }).await?)
    }

    /// `SISMEMBER`: whether `member` is in the set.
    pub async fn sismember(&self, key: &str, member: &str) -> Result<bool> {
        let request = Request::SIsMember { key: key.to_string(), member: member.to_string() };
        Ok(integer(self.execute(request).await?)? > 0)
    }

    /// `SSCAN`: one step of a walk over the set in ascending member order.
    /// Start with the cursor `"0"`; pass the returned cursor to the next
    /// call until it is `"0"` again. `count` (1 to 10000, default 10) is how
    /// many members a call returns. See [`crate::scan`] for what a walk
    /// guarantees while the set changes.
    pub async fn sscan(&self, key: &str, cursor: &str, count: Option<usize>) -> Result<(String, Vec<String>)> {
        scan_page(self.execute(Request::SScan { key: key.to_string(), cursor: cursor.to_string(), count, pattern: None }).await?)
    }

    // Hashes

    /// `HSET`: set `field` in the hash. Returns `true` if the field is new,
    /// `false` if an existing field was overwritten.
    pub async fn hset(&self, key: &str, field: &str, value: &str) -> Result<bool> {
        let request = Request::HSet { key: key.to_string(), field: field.to_string(), value: value.to_string() };
        Ok(integer(self.execute(request).await?)? > 0)
    }

    /// `HGET`: the value of `field` in the hash.
    pub async fn hget(&self, key: &str, field: &str) -> Result<Option<String>> {
        optional_string(self.execute(Request::HGet { key: key.to_string(), field: field.to_string() }).await?)
    }

    /// `HGETALL`: every field and value of the hash. Empty if the key does
    /// not exist.
    pub async fn hgetall(&self, key: &str) -> Result<HashMap<String, String>> {
        let flat = strings(self.execute(Request::HGetAll { key: key.to_string() }).await?)?;
        let mut hash = HashMap::with_capacity(flat.len() / 2);
        let mut items = flat.into_iter();
        while let (Some(field), Some(value)) = (items.next(), items.next()) {
            hash.insert(field, value);
        }
        Ok(hash)
    }

    /// `HSCAN`: one step of a walk over the hash in ascending field order,
    /// as `(field, value)` pairs. Cursors and `count` as for
    /// [`Database::sscan`].
    pub async fn hscan(&self, key: &str, cursor: &str, count: Option<usize>) -> Result<(String, Vec<(String, String)>)> {
        let request = Request::HScan { key: key.to_string(), cursor: cursor.to_string(), count, pattern: None };
        let (next, flat) = scan_page(self.execute(request).await?)?;
        let mut items = flat.into_iter();
        let mut pairs = Vec::with_capacity(items.len() / 2);
        while let (Some(field), Some(value)) = (items.next(), items.next()) {
            pairs.push((field, value));
        }
        Ok((next, pairs))
    }

    // Sorted sets

    /// `ZADD`: add `member` with `score`, or update its score. Returns
    /// `true` if the member is new. A NaN score is refused with
    /// `ERR value is not a valid float`; infinities are accepted; `-0.0`
    /// is stored as `0.0`.
    pub async fn zadd(&self, key: &str, score: f64, member: &str) -> Result<bool> {
        let request = Request::ZAdd { key: key.to_string(), members: vec![(score, member.to_string())] };
        Ok(integer(self.execute(request).await?)? > 0)
    }

    /// `ZSCORE`: the score of `member`.
    pub async fn zscore(&self, key: &str, member: &str) -> Result<Option<f64>> {
        let request = Request::ZScore { key: key.to_string(), member: member.to_string() };
        match optional_string(self.execute(request).await?)? {
            Some(score) => score
                .parse()
                .map(Some)
                .map_err(|_| DiskDBError::Protocol(format!("Unexpected score in reply: {}", score))),
            None => Ok(None),
        }
    }

    /// `ZRANGE`: the members ranked `start` to `stop` by ascending score,
    /// both inclusive, without their scores. Negative indexes count from
    /// the end.
    pub async fn zrange(&self, key: &str, start: i64, stop: i64) -> Result<Vec<String>> {
        let request = Request::ZRange { key: key.to_string(), start, stop, with_scores: false };
        strings(self.execute(request).await?)
    }

    /// `ZSCAN`: one step of a walk over the sorted set in ascending member
    /// order (not score order), as `(member, score)` pairs. Cursors and
    /// `count` as for [`Database::sscan`].
    pub async fn zscan(&self, key: &str, cursor: &str, count: Option<usize>) -> Result<(String, Vec<(String, f64)>)> {
        let request = Request::ZScan { key: key.to_string(), cursor: cursor.to_string(), count, pattern: None };
        let (next, flat) = scan_page(self.execute(request).await?)?;
        let mut items = flat.into_iter();
        let mut pairs = Vec::with_capacity(items.len() / 2);
        while let (Some(member), Some(score)) = (items.next(), items.next()) {
            let score = score.parse().map_err(|_| DiskDBError::Protocol(format!("Unexpected score in reply: {}", score)))?;
            pairs.push((member, score));
        }
        Ok((next, pairs))
    }

    // Lifecycle

    /// Force everything written so far to disk: sync the write-ahead log and
    /// flush the memtables to table files.
    pub async fn flush(&self) -> Result<()> {
        self.executor.storage().flush().await
    }

    /// Write a consistent snapshot of the whole database and return the
    /// directory it was written to. `name` becomes the directory name inside
    /// the backup directory ([`StorageOptions::backup_dir`], by default
    /// `<database>-backups` next to the database); `None` picks a name from
    /// the current time. An existing backup is never overwritten.
    pub async fn backup(&self, name: Option<&str>) -> Result<String> {
        self.executor.storage().backup(name).await
    }

    /// The storage format marker of the database: as found (or written)
    /// when it was opened, or format version 3 (minimum reader version 2)
    /// once a key of a format-2 database has been given an expiry time.
    pub fn format(&self) -> FormatMarker {
        self.storage.format()
    }

    // Sharing

    /// A [`Server`] on this database that shares this handle's executor, so
    /// commands from its clients and from this handle are atomic with
    /// respect to each other.
    ///
    /// Only the network settings of `config` are used. `database_path`,
    /// `sync_mode`, `block_cache_mb` and `backup_path` were decided when the
    /// database was opened. The server flushes the database when it shuts
    /// down; the handle stays usable afterwards.
    pub fn server(&self, config: Config) -> Result<Server> {
        Server::with_executor(config, self.executor.clone())
    }

    /// Like [`Database::server`], for an [`OptimizedServer`].
    pub fn optimized_server(&self, config: Config) -> Result<OptimizedServer> {
        OptimizedServer::with_executor(config, self.executor.clone())
    }

    /// The executor behind this handle, for code that needs it directly,
    /// such as [`Server::with_executor`].
    pub fn executor(&self) -> Arc<CommandExecutor> {
        self.executor.clone()
    }

    /// The storage behind this handle.
    ///
    /// Writing through it bypasses the executor's key locks. Do not build a
    /// second [`CommandExecutor`] or a [`Server::new`] on it while this
    /// handle is in use.
    pub fn storage(&self) -> Arc<dyn Storage> {
        self.executor.storage().clone()
    }
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").field("format", &self.format()).finish_non_exhaustive()
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn unexpected(response: Response) -> DiskDBError {
    DiskDBError::Protocol(format!("Unexpected reply type: {:?}", response))
}

fn optional_string(response: Response) -> Result<Option<String>> {
    match response {
        Response::String(value) => Ok(value),
        Response::Null => Ok(None),
        other => Err(unexpected(other)),
    }
}

fn integer(response: Response) -> Result<i64> {
    match response {
        Response::Integer(value) => Ok(value),
        other => Err(unexpected(other)),
    }
}

fn count(response: Response) -> Result<usize> {
    let value = integer(response)?;
    usize::try_from(value).map_err(|_| unexpected(Response::Integer(value)))
}

fn strings(response: Response) -> Result<Vec<String>> {
    match response {
        Response::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Response::String(Some(value)) => Ok(value),
                other => Err(unexpected(other)),
            })
            .collect(),
        other => Err(unexpected(other)),
    }
}

/// An array of strings, or nil.
fn optional_strings(response: Response) -> Result<Option<Vec<String>>> {
    match response {
        Response::Null | Response::String(None) => Ok(None),
        other => strings(other).map(Some),
    }
}

/// The cursor and the flat elements of a scan reply.
fn scan_page(response: Response) -> Result<(String, Vec<String>)> {
    match response {
        Response::Array(mut parts) if parts.len() == 2 => {
            let elements = strings(parts.pop().expect("two parts"))?;
            match parts.pop() {
                Some(Response::String(Some(cursor))) => Ok((cursor, elements)),
                other => Err(unexpected(other.unwrap_or(Response::Null))),
            }
        }
        other => Err(unexpected(other)),
    }
}
