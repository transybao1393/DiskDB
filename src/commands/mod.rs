use crate::clock::{Clock, SystemClock};
use crate::data_types::{parse_stream_range, DataType, XAddId, NOT_A_FLOAT, WRONGTYPE};
use crate::error::{DiskDBError, Result};
use crate::metrics::Metrics;
use crate::protocol::{Request, Response, SetCondition};
use crate::scan;
use crate::storage::engine::EngineContext;
use crate::storage::Storage;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;

/// Number of lock stripes guarding read-modify-write commands.
const LOCK_STRIPES: usize = 256;

/// Executes parsed requests against a [`Storage`].
///
/// Each executor has its own key locks, so everything that should see
/// read-modify-write commands (`INCR`, `LPUSH`, `HSET`, ...) as atomic must
/// go through the same executor. [`Database`](crate::Database) owns one and
/// hands it to the servers it creates.
pub struct CommandExecutor {
    storage: Arc<dyn Storage>,
    /// Striped per-key locks. Commands that read a value, change it and write
    /// it back hold the stripe for their key, so concurrent updates to the
    /// same key cannot overwrite each other.
    locks: Vec<Mutex<()>>,
    /// The time source for time-dependent commands (`XADD key *`).
    clock: Arc<dyn Clock>,
    /// Number of commands being executed. See [`crate::watch`].
    executing: Arc<AtomicUsize>,
    /// What `INFO`, `SLOWLOG` and the metrics endpoint report.
    metrics: Arc<Metrics>,
}

/// Counts a command as executing until dropped, so that a cancelled command
/// is counted out as well.
struct Executing<'a>(&'a AtomicUsize);

impl<'a> Executing<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Executing<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl CommandExecutor {
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self::with_clock(storage, Arc::new(SystemClock))
    }

    /// Like [`CommandExecutor::new`], with the time taken from `clock`
    /// instead of the system. Tests pass a
    /// [`ManualClock`](crate::clock::ManualClock) to make time-dependent
    /// replies repeatable.
    pub fn with_clock(storage: Arc<dyn Storage>, clock: Arc<dyn Clock>) -> Self {
        Self {
            storage,
            locks: (0..LOCK_STRIPES).map(|_| Mutex::new(())).collect(),
            clock,
            executing: Arc::new(AtomicUsize::new(0)),
            metrics: Arc::new(Metrics::new()),
        }
    }

    /// The counters of this executor: every command it has executed, the
    /// slow log, and the connections of the servers that use it.
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    /// The number of commands this executor is executing, for the server's
    /// [`RuntimeWatch`](crate::watch::RuntimeWatch).
    pub(crate) fn executing(&self) -> Arc<AtomicUsize> {
        self.executing.clone()
    }

    /// The storage this executor reads and writes.
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    fn stripe(key: &str) -> usize {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() as usize) % LOCK_STRIPES
    }

    /// Keys a request writes to. Read-only requests return nothing.
    fn write_keys(request: &Request) -> Vec<&str> {
        match request {
            Request::Set { key, .. }
            | Request::SetWith { key, .. }
            | Request::SetNx { key, .. }
            | Request::HSetMany { key, .. }
            | Request::Incr { key }
            | Request::Decr { key }
            | Request::IncrBy { key, .. }
            | Request::DecrBy { key, .. }
            | Request::Append { key, .. }
            | Request::LPush { key, .. }
            | Request::RPush { key, .. }
            | Request::LPop { key, .. }
            | Request::RPop { key, .. }
            | Request::SAdd { key, .. }
            | Request::SRem { key, .. }
            | Request::HSet { key, .. }
            | Request::HDel { key, .. }
            | Request::ZAdd { key, .. }
            | Request::ZRem { key, .. }
            | Request::JsonSet { key, .. }
            | Request::JsonDel { key, .. }
            | Request::XAdd { key, .. } => vec![key.as_str()],
            Request::Del { keys } => keys.iter().map(String::as_str).collect(),
            Request::MSet { pairs } => pairs.iter().map(|(key, _)| key.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    /// The argument checks that do not depend on what is stored. They run
    /// before any key is looked at and before a storage format's own engine
    /// sees the request, so every engine gets requests that passed them:
    ///
    /// - `ZADD`: no score is NaN, and a score of `-0` is `0`: the two are
    ///   the same number, and a sorted set must not order one before the
    ///   other or print the sign.
    /// - `XADD`: the ID is `*`, `<ms>-*`, `<ms>` or `<ms>-<seq>`, and not `0-0`.
    /// - `XRANGE`: both bounds are `-`, `+`, `<ms>` or `<ms>-<seq>`.
    /// - `HSCAN`, `SSCAN`, `ZSCAN`: the cursor is one, and `COUNT` is in
    ///   `1..=10000` ([`crate::scan::arguments`]).
    /// - `DEL`: a key named more than once is kept once, so it is deleted
    ///   and counted once.
    ///
    /// Returns the request to run, or the error reply.
    fn checked(mut request: Request) -> std::result::Result<Request, Response> {
        match &mut request {
            Request::ZAdd { members, .. } => {
                if members.iter().any(|(score, _)| score.is_nan()) {
                    return Err(Response::Error(NOT_A_FLOAT.to_string()));
                }
                for (score, _) in members.iter_mut() {
                    if *score == 0.0 {
                        *score = 0.0;
                    }
                }
            }
            Request::XAdd { id, .. } => {
                XAddId::parse(id).map_err(Response::Error)?;
            }
            Request::XRange { start, end, .. } | Request::XRangeEntries { start, end, .. } => {
                parse_stream_range(start, end).map_err(Response::Error)?;
            }
            Request::HScan { cursor, count, .. }
            | Request::SScan { cursor, count, .. }
            | Request::ZScan { cursor, count, .. } => {
                // The text a parser's refusal of the same arguments has.
                scan::arguments(cursor, *count)
                    .map_err(|message| Response::Error(DiskDBError::Protocol(message.to_string()).to_string()))?;
            }
            Request::Del { keys } => {
                let mut seen = std::collections::HashSet::new();
                keys.retain(|key| seen.insert(key.clone()));
            }
            _ => {}
        }
        Ok(request)
    }

    /// Run one request and return its reply.
    ///
    /// Every request is timed and counted in [`CommandExecutor::metrics`]:
    /// two readings of the clock and three atomic additions, and for a
    /// command at least as slow as the slow-log threshold an entry in the
    /// slow log. The time includes the wait for the key locks and for the
    /// write.
    pub async fn execute(&self, request: Request) -> Result<Response> {
        let command = request.command_id();
        // What a slow-log entry shows of the request, taken now because
        // running the request consumes it.
        let summary = self.metrics.summary_of(&request);
        let started = Instant::now();
        let result = self.execute_counted(request).await;
        let failed = matches!(&result, Err(_) | Ok(Response::Error(_)));
        self.metrics.record(command, started.elapsed(), failed, summary.as_ref());
        result
    }

    /// The text of `INFO [section]`.
    fn info(&self, section: Option<&str>) -> Response {
        Response::String(Some(self.metrics.info(section, &self.storage.stats())))
    }

    async fn execute_counted(&self, request: Request) -> Result<Response> {
        let _executing = Executing::new(&self.executing);
        // What is answered from the counters and from what the storage
        // reports about itself, whatever the storage format.
        let request = match request {
            Request::Info => return Ok(self.info(None)),
            Request::InfoSection { section } => return Ok(self.info(Some(&section))),
            Request::Slowlog { action } => return Ok(self.metrics.slowlog_reply(action)),
            Request::DbSize => {
                let keys = self.storage.key_count(self.clock.now_ms()).await?;
                return Ok(Response::Integer(i64::try_from(keys).unwrap_or(i64::MAX)));
            }
            other => other,
        };
        let request = match Self::checked(request) {
            Ok(request) => request,
            Err(reply) => return Ok(reply),
        };

        // Take stripes in ascending order so multi-key commands cannot deadlock.
        let mut stripes: Vec<usize> = Self::write_keys(&request)
            .into_iter()
            .map(Self::stripe)
            .collect();
        stripes.sort_unstable();
        stripes.dedup();

        let mut guards = Vec::with_capacity(stripes.len());
        for stripe in stripes {
            guards.push(self.locks[stripe].lock().await);
        }

        self.execute_locked(request).await
    }

    async fn execute_locked(&self, request: Request) -> Result<Response> {
        // A storage format with an engine of its own runs the request there,
        // under the locks taken by `execute`. Format 1 has none and runs on
        // the code below.
        if let Some(engine) = self.storage.command_engine() {
            return engine.execute(request, EngineContext { clock: self.clock.as_ref() }).await;
        }

        match request {
            // String operations
            Request::Get { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::String(value)) => Ok(Response::String(Some(value))),
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Null),
                }
            }
            Request::Set { key, value } => {
                self.storage.set(&key, DataType::String(value)).await?;
                Ok(Response::Ok)
            }
            Request::SetWith { key, value, condition, get } => {
                self.set_with_format1(&key, value, condition, get, (Response::Ok, Response::Null)).await
            }
            Request::SetNx { key, value } => {
                let replies = (Response::Integer(1), Response::Integer(0));
                self.set_with_format1(&key, value, Some(SetCondition::IfAbsent), false, replies).await
            }
            Request::StrLen { key } => match self.storage.get(&key).await? {
                Some(DataType::String(value)) => Ok(Response::Integer(value.len() as i64)),
                Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                None => Ok(Response::Integer(0)),
            },
            Request::MGet { keys } => {
                // As in format 2: a reserved key refuses the whole request.
                let mut values = Vec::with_capacity(keys.len());
                for key in &keys {
                    values.push(match self.storage.get(key).await? {
                        Some(DataType::String(value)) => Response::String(Some(value)),
                        _ => Response::Null,
                    });
                }
                Ok(Response::Array(values))
            }
            Request::MSet { pairs } => {
                self.storage.set_strings(pairs).await?;
                Ok(Response::Ok)
            }
            Request::Incr { key } => {
                self.execute_incr(&key, 1).await
            }
            Request::Decr { key } => {
                self.execute_incr(&key, -1).await
            }
            Request::IncrBy { key, delta } => {
                self.execute_incr(&key, delta).await
            }
            Request::DecrBy { key, delta } => {
                match delta.checked_neg() {
                    Some(delta) => self.execute_incr(&key, delta).await,
                    None => Ok(Response::Error("Increment or decrement would overflow".to_string())),
                }
            }
            Request::Append { key, value } => {
                let result = match self.storage.get(&key).await? {
                    Some(DataType::String(mut s)) => {
                        s.push_str(&value);
                        let len = s.len();
                        self.storage.set(&key, DataType::String(s)).await?;
                        len
                    }
                    None => {
                        let len = value.len();
                        self.storage.set(&key, DataType::String(value)).await?;
                        len
                    }
                    Some(_) => return Ok(Response::Error(WRONGTYPE.to_string())),
                };
                Ok(Response::Integer(result as i64))
            }
            
            // List operations
            Request::LPush { key, values } => {
                let mut data = self.storage.get_or_create_list(&key).await?;
                let count = data.lpush(values).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(count as i64))
            }
            Request::RPush { key, values } => {
                let mut data = self.storage.get_or_create_list(&key).await?;
                let count = data.rpush(values).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(count as i64))
            }
            Request::LPop { key, count } => self.pop_format1(&key, count, true).await,
            Request::RPop { key, count } => self.pop_format1(&key, count, false).await,
            Request::LRange { key, start, stop } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.lrange(start, stop) {
                        Ok(values) => Ok(Response::Array(values.into_iter().map(|v| Response::String(Some(v))).collect())),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Array(vec![])),
                }
            }
            Request::LLen { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::List(list)) => Ok(Response::Integer(list.len() as i64)),
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Set operations
            Request::SAdd { key, members } => {
                let mut data = self.storage.get_or_create_set(&key).await?;
                let added = data.sadd(members).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(added as i64))
            }
            Request::SRem { key, members } => {
                match self.storage.get(&key).await? {
                    Some(mut data) => {
                        let removed = data.srem(members).map_err(DiskDBError::Command)?;
                        if data.as_set().map(|s| s.is_empty()).unwrap_or(false) {
                            self.storage.delete(&key).await?;
                        } else {
                            self.storage.set(&key, data).await?;
                        }
                        Ok(Response::Integer(removed as i64))
                    }
                    None => Ok(Response::Integer(0)),
                }
            }
            Request::SMembers { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::Set(set)) => {
                        let members: Vec<Response> = set.into_iter().map(|v| Response::String(Some(v))).collect();
                        Ok(Response::Array(members))
                    }
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Array(vec![])),
                }
            }
            Request::SIsMember { key, member } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.sismember(&member) {
                        Ok(is_member) => Ok(Response::Integer(if is_member { 1 } else { 0 })),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Integer(0)),
                }
            }
            Request::SCard { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::Set(set)) => Ok(Response::Integer(set.len() as i64)),
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Hash operations
            Request::HSet { key, field, value } => {
                let mut data = self.storage.get_or_create_hash(&key).await?;
                let is_new = data.hset(field, value).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(if is_new { 1 } else { 0 }))
            }
            Request::HSetMany { key, pairs } => {
                // One value, so one write: all of the fields or none.
                let mut data = self.storage.get_or_create_hash(&key).await?;
                let mut added = 0;
                for (field, value) in pairs {
                    if data.hset(field, value).map_err(DiskDBError::Command)? {
                        added += 1;
                    }
                }
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(added))
            }
            Request::HMGet { key, fields } => match self.storage.get(&key).await? {
                Some(DataType::Hash(hash)) => Ok(Response::Array(
                    fields
                        .iter()
                        .map(|field| hash.get(field).map_or(Response::Null, |value| Response::String(Some(value.clone()))))
                        .collect(),
                )),
                Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                None => Ok(Response::Array(vec![Response::Null; fields.len()])),
            },
            Request::HLen { key } => match self.storage.get(&key).await? {
                Some(DataType::Hash(hash)) => Ok(Response::Integer(hash.len() as i64)),
                Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                None => Ok(Response::Integer(0)),
            },
            Request::HGet { key, field } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.hget(&field) {
                        Ok(Some(value)) => Ok(Response::String(Some(value))),
                        Ok(None) => Ok(Response::Null),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Null),
                }
            }
            Request::HDel { key, fields } => {
                match self.storage.get(&key).await? {
                    Some(mut data) => {
                        let deleted = data.hdel(fields).map_err(DiskDBError::Command)?;
                        if data.as_hash().map(|h| h.is_empty()).unwrap_or(false) {
                            self.storage.delete(&key).await?;
                        } else {
                            self.storage.set(&key, data).await?;
                        }
                        Ok(Response::Integer(deleted as i64))
                    }
                    None => Ok(Response::Integer(0)),
                }
            }
            Request::HGetAll { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::Hash(hash)) => {
                        let mut result = Vec::new();
                        for (field, value) in hash {
                            result.push(Response::String(Some(field)));
                            result.push(Response::String(Some(value)));
                        }
                        Ok(Response::Array(result))
                    }
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Array(vec![])),
                }
            }
            Request::HExists { key, field } => {
                match self.storage.get(&key).await? {
                    Some(DataType::Hash(hash)) => {
                        Ok(Response::Integer(if hash.contains_key(&field) { 1 } else { 0 }))
                    }
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Sorted Set operations
            Request::ZAdd { key, members } => {
                let mut data = self.storage.get_or_create_sorted_set(&key).await?;
                let added = data.zadd(members).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Integer(added as i64))
            }
            Request::ZRem { key, members } => {
                match self.storage.get(&key).await? {
                    Some(mut data) => {
                        let removed = data.zrem(members).map_err(DiskDBError::Command)?;
                        if data.as_sorted_set().map(|z| z.is_empty()).unwrap_or(false) {
                            self.storage.delete(&key).await?;
                        } else {
                            self.storage.set(&key, data).await?;
                        }
                        Ok(Response::Integer(removed as i64))
                    }
                    None => Ok(Response::Integer(0)),
                }
            }
            Request::ZRange { key, start, stop, with_scores } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.zrange(start, stop, with_scores) {
                        Ok(members) => {
                            let result: Vec<Response> = members.into_iter()
                                .flat_map(|(member, score)| {
                                    if let Some(s) = score {
                                        vec![Response::String(Some(member)), Response::String(Some(s.to_string()))]
                                    } else {
                                        vec![Response::String(Some(member))]
                                    }
                                })
                                .collect();
                            Ok(Response::Array(result))
                        }
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Array(vec![])),
                }
            }
            Request::ZScore { key, member } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.zscore(&member) {
                        Ok(Some(score)) => Ok(Response::String(Some(score.to_string()))),
                        Ok(None) => Ok(Response::Null),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Null),
                }
            }
            Request::ZCard { key } => {
                match self.storage.get(&key).await? {
                    Some(DataType::SortedSet(zset)) => Ok(Response::Integer(zset.len() as i64)),
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Cursor commands
            Request::HScan { key, cursor, count } => self.scan_format1(&key, &cursor, count, "hash").await,
            Request::SScan { key, cursor, count } => self.scan_format1(&key, &cursor, count, "set").await,
            Request::ZScan { key, cursor, count } => self.scan_format1(&key, &cursor, count, "zset").await,

            // JSON operations
            Request::JsonSet { key, path, value } => {
                let json_value: serde_json::Value = serde_json::from_str(&value)
                    .map_err(|e| DiskDBError::Protocol(format!("Invalid JSON: {}", e)))?;
                
                let mut data = match self.storage.get(&key).await? {
                    Some(DataType::Json(j)) => DataType::Json(j),
                    Some(_) => return Ok(Response::Error(WRONGTYPE.to_string())),
                    None => DataType::Json(serde_json::Value::Null),
                };
                
                data.json_set(&path, json_value).map_err(DiskDBError::Command)?;
                self.storage.set(&key, data).await?;
                Ok(Response::Ok)
            }
            Request::JsonGet { key, path } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.json_get(&path) {
                        Ok(Some(value)) => Ok(Response::String(Some(value.to_string()))),
                        Ok(None) => Ok(Response::Null),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Null),
                }
            }
            Request::JsonDel { key, path } => {
                if path != "$" && path != "." {
                    return Ok(Response::Error("Complex JSON paths not yet implemented".to_string()));
                }
                match self.storage.get(&key).await? {
                    Some(DataType::Json(_)) => {
                        self.storage.delete(&key).await?;
                        Ok(Response::Integer(1))
                    }
                    Some(_) => Ok(Response::Error(WRONGTYPE.to_string())),
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Stream operations
            Request::XAdd { key, id, fields } => {
                let mut data = self.storage.get_or_create_stream(&key).await?;
                match data.xadd_at(Some(id), fields, self.clock.now_ms()) {
                    Ok(entry_id) => {
                        self.storage.set(&key, data).await?;
                        Ok(Response::String(Some(entry_id)))
                    }
                    Err(e) => Ok(Response::Error(e)),
                }
            }
            Request::XRange { key, start, end, count } => self.xrange_format1(&key, &start, &end, count, false).await,
            Request::XRangeEntries { key, start, end, count } => {
                self.xrange_format1(&key, &start, &end, count, true).await
            }
            Request::XLen { key } => {
                match self.storage.get(&key).await? {
                    Some(data) => match data.xlen() {
                        Ok(len) => Ok(Response::Integer(len as i64)),
                        Err(e) => Ok(Response::Error(e)),
                    },
                    None => Ok(Response::Integer(0)),
                }
            }
            
            // Utility operations
            Request::Type { key } => {
                match self.storage.get_type(&key).await? {
                    Some(type_name) => Ok(Response::String(Some(type_name))),
                    None => Ok(Response::String(Some("none".to_string()))),
                }
            }
            Request::Del { keys } => {
                let deleted = self.storage.delete_multiple(&keys).await?;
                Ok(Response::Integer(deleted as i64))
            }
            Request::Exists { keys } => {
                let count = self.storage.exists_multiple(&keys).await?;
                Ok(Response::Integer(count as i64))
            }
            Request::Ping => Ok(Response::String(Some("PONG".to_string()))),
            Request::Echo { message } => Ok(Response::String(Some(message))),
            Request::FlushDb => {
                // For now, return error as this is dangerous
                Ok(Response::Error("FLUSHDB not implemented for safety".to_string()))
            }
            Request::Backup { name } => {
                let path = self.storage.backup(name.as_deref()).await?;
                Ok(Response::String(Some(path)))
            }
            // Authentication is per connection and is decided by the serve
            // loops. A request that gets here came from embedded use.
            Request::Auth { .. } => Ok(Response::Error(crate::auth::NOT_A_CONNECTION.to_string())),
            // Connection set-up commands. Closing after QUIT and the AUTH
            // option of HELLO belong to the serve loops.
            Request::Quit => Ok(Response::Ok),
            Request::Hello { version: Some(version), .. } if version != 2 => {
                Ok(Response::Error(crate::auth::NOPROTO.to_string()))
            }
            Request::Hello { auth: Some(_), .. } => Ok(Response::Error(crate::auth::NOT_A_CONNECTION.to_string())),
            Request::Hello { .. } => {
                let text = |value: &str| Response::String(Some(value.to_string()));
                Ok(Response::Array(vec![
                    text("server"), text("diskdb"),
                    text("version"), text(env!("CARGO_PKG_VERSION")),
                    text("proto"), Response::Integer(2),
                    text("id"), Response::Integer(0),
                    text("mode"), text("standalone"),
                    text("role"), text("master"),
                    text("modules"), Response::Array(vec![]),
                ]))
            }
            Request::Select { db: 0 } => Ok(Response::Ok),
            Request::Select { .. } => Ok(Response::Error("ERR DB index is out of range".to_string())),
            Request::Client { subcommand, .. } => match subcommand.as_str() {
                // Accepted and ignored.
                "SETNAME" | "SETINFO" => Ok(Response::Ok),
                "GETNAME" => Ok(Response::Null),
                "ID" => Ok(Response::Integer(0)),
                _ => Ok(Response::Error(format!("ERR unknown CLIENT subcommand '{}'", subcommand))),
            },
            Request::CommandInfo { args } => match args.first().map(|arg| arg.to_ascii_uppercase()).as_deref() {
                Some("COUNT") => Ok(Response::Integer(0)),
                // No command table: clients treat it as "nothing known".
                _ => Ok(Response::Array(vec![])),
            },
            // Answered in `execute_counted`, before a request gets here.
            Request::Info | Request::InfoSection { .. } | Request::DbSize | Request::Slowlog { .. } => Err(
                DiskDBError::Database("INFO, DBSIZE and SLOWLOG are answered before the storage format is looked at".to_string()),
            ),
        }
    }

    /// `SET` with `NX` or `XX` and/or `GET`, and `SETNX`, on a format-1
    /// database. `on_set` and `on_kept` are the replies when the value was
    /// and was not set; with `get` the reply is instead the string the key
    /// held before, or nil, and a key that holds another type is the
    /// `WRONGTYPE` error and is left as it is.
    async fn set_with_format1(
        &self,
        key: &str,
        value: String,
        condition: Option<SetCondition>,
        get: bool,
        (on_set, on_kept): (Response, Response),
    ) -> Result<Response> {
        let existing = self.storage.get(key).await?;
        let old = match (get, &existing) {
            (false, _) => None,
            (true, None) => Some(Response::Null),
            (true, Some(DataType::String(old))) => Some(Response::String(Some(old.clone()))),
            (true, Some(_)) => return Ok(Response::Error(WRONGTYPE.to_string())),
        };
        let wanted = match condition {
            None => true,
            Some(SetCondition::IfAbsent) => existing.is_none(),
            Some(SetCondition::IfExists) => existing.is_some(),
        };
        if !wanted {
            return Ok(old.unwrap_or(on_kept));
        }
        self.storage.set(key, DataType::String(value)).await?;
        Ok(old.unwrap_or(on_set))
    }

    /// `XRANGE` on a format-1 database: one flat array of each ID followed
    /// by its fields and values, or with `nested` Redis's shape, one
    /// `[id, [field, value, ...]]` array per entry.
    async fn xrange_format1(
        &self,
        key: &str,
        start: &str,
        end: &str,
        count: Option<usize>,
        nested: bool,
    ) -> Result<Response> {
        let entries = match self.storage.get(key).await? {
            Some(data) => match data.xrange(start, end, count) {
                Ok(entries) => entries,
                Err(e) => return Ok(Response::Error(e)),
            },
            None => return Ok(Response::Array(vec![])),
        };
        let mut result = Vec::new();
        for entry in entries {
            let id = Response::String(Some(entry.id.clone()));
            let mut fields = Vec::with_capacity(entry.fields.len() * 2);
            for (field, value) in entry.fields {
                fields.push(Response::String(Some(field)));
                fields.push(Response::String(Some(value)));
            }
            if nested {
                result.push(Response::Array(vec![id, Response::Array(fields)]));
            } else {
                result.push(id);
                result.append(&mut fields);
            }
        }
        Ok(Response::Array(result))
    }
    
    /// `HSCAN`, `SSCAN` or `ZSCAN` on a format-1 database.
    ///
    /// Format 1 stores a collection as one value, and a hash or set in no
    /// particular order, so every call reads the whole collection and picks
    /// out the `COUNT` elements that follow the cursor in field or member
    /// order: O(n) per call whatever `COUNT` is, and O(n² / COUNT) for a
    /// full walk. The cursor and the elements of each call are those of
    /// [`crate::scan`], the same as in format 2.
    async fn scan_format1(&self, key: &str, cursor: &str, count: Option<usize>, wanted: &str) -> Result<Response> {
        let (position, count) = scan::arguments(cursor, count).map_err(|message| DiskDBError::Protocol(message.to_string()))?;
        /// What follows a field or member in the reply.
        enum Second {
            Nothing,
            Value(String),
            /// Printed as ZSCORE prints it, and only for the elements returned.
            Score(f64),
        }
        let mut elements: Vec<(String, Second)> = match (self.storage.get(key).await?, wanted) {
            (None, _) => Vec::new(),
            (Some(DataType::Hash(hash)), "hash") => {
                hash.into_iter().map(|(field, value)| (field, Second::Value(value))).collect()
            }
            (Some(DataType::Set(set)), "set") => set.into_iter().map(|member| (member, Second::Nothing)).collect(),
            (Some(DataType::SortedSet(zset)), "zset") => {
                zset.into_iter().map(|(member, score)| (member, Second::Score(score))).collect()
            }
            (Some(_), _) => return Ok(Response::Error(WRONGTYPE.to_string())),
        };
        // Only what lies after the cursor matters, and of that only the
        // first `count` elements and whether anything follows them. A
        // selection finds those without sorting the rest.
        if let scan::Position::After(after) = &position {
            elements.retain(|element| element.0.as_bytes() > after.as_slice());
        }
        let by_member = |a: &(String, Second), b: &(String, Second)| a.0.as_bytes().cmp(b.0.as_bytes());
        if elements.len() > count + 1 {
            elements.select_nth_unstable_by(count, by_member);
            elements[..count].sort_unstable_by(by_member);
            if elements[count - 1].0.len() <= scan::MAX_CURSOR_MEMBER_BYTES {
                // The call ends at the `count`th element; one more is kept
                // to show that the walk does not.
                elements.truncate(count + 1);
            } else {
                // The call has to go on past a member too long for a
                // cursor: it needs the order of what follows.
                elements.sort_unstable_by(by_member);
            }
        } else {
            elements.sort_unstable_by(by_member);
        }
        let (page, next) = scan::page(&elements, |element| element.0.as_bytes(), &scan::Position::Start, count);
        let mut reply = Vec::with_capacity(page.len() * 2);
        for (member, second) in page {
            reply.push(Response::String(Some(member.clone())));
            match second {
                Second::Nothing => {}
                Second::Value(value) => reply.push(Response::String(Some(value.clone()))),
                Second::Score(score) => reply.push(Response::String(Some(score.to_string()))),
            }
        }
        Ok(scan::reply(next, reply))
    }

    /// `LPOP` and `RPOP` on a format-1 database. Without `count` the reply
    /// is the item or nil; with it, an array of up to `count` items in the
    /// order they are popped, or nil if the key does not exist. A list
    /// that becomes empty is deleted.
    async fn pop_format1(&self, key: &str, count: Option<usize>, from_head: bool) -> Result<Response> {
        let mut data = match self.storage.get(key).await? {
            Some(data) => data,
            None => return Ok(Response::Null),
        };
        let DataType::List(list) = &mut data else {
            return Ok(Response::Error(WRONGTYPE.to_string()));
        };
        let take = count.unwrap_or(1).min(list.len());
        let mut popped: Vec<String> = if from_head {
            list.drain(..take).collect()
        } else {
            let mut tail = list.split_off(list.len() - take);
            tail.reverse();
            tail
        };
        if !popped.is_empty() {
            if list.is_empty() {
                self.storage.delete(key).await?;
            } else {
                self.storage.set(key, data).await?;
            }
        }
        Ok(match count {
            None => popped.pop().map_or(Response::Null, |item| Response::String(Some(item))),
            Some(_) => Response::Array(popped.into_iter().map(|item| Response::String(Some(item))).collect()),
        })
    }

    async fn execute_incr(&self, key: &str, delta: i64) -> Result<Response> {
        let result = match self.storage.get(key).await? {
            Some(mut data) => {
                let new_val = data.incr(delta).map_err(DiskDBError::Command)?;
                self.storage.set(key, data).await?;
                new_val
            }
            None => {
                let data = DataType::String(delta.to_string());
                self.storage.set(key, data).await?;
                delta
            }
        };
        Ok(Response::Integer(result))
    }
}