//! Transactions: running the commands of an `EXEC` as one, and `WATCH`.
//!
//! # `EXEC`
//!
//! [`CommandExecutor::transaction`] takes the executor's world lock
//! exclusively, which every other command and the expiry sweeper hold
//! shared while they run. So nothing else reads or writes while the
//! transaction runs: no other client sees a part of it, and what its
//! commands read cannot change before their changes are written. The
//! commands run one after the other on the storage engine's transaction
//! ([`EngineTransaction`](crate::storage::engine::EngineTransaction)), each
//! seeing what the ones before it did, and their changes are written as
//! one batch: after a crash all of them are there or none is.
//!
//! The price is that an `EXEC` stalls every other command for as long as
//! it runs. Nothing waits for the network inside it. How long each `EXEC`
//! held the lock is counted ([`Metrics::exec_lock_held`]), and a hold at
//! least as long as the slow-log threshold is logged as a warning.
//!
//! # `WATCH`
//!
//! The [`WatchRegistry`] of an executor knows which connection watches
//! which key. After every command that wrote, the executor marks the
//! watches of the keys the command names as written ([`touch`]): marking
//! is by the command's key arguments, so a write that changed nothing (a
//! `DEL` of a missing key, an `SREM` of a missing member) marks too. A
//! command that answered with an error wrote nothing and marks nothing.
//! The sweeper marks the keys it removes. An `EXEC` whose watch is marked
//! runs nothing.
//!
//! Marking happens while the writing command still holds the world lock
//! shared, and `EXEC` looks at its watch while holding it exclusively, so
//! a write that was in progress when `EXEC` arrived has marked by the time
//! `EXEC` looks.
//!
//! A watched key whose value expires is a change as well, as in Redis:
//! `EXEC` looks at each watched key and runs nothing if an expired value
//! lies there that had not expired when the key was watched.
//!
//! [`touch`]: WatchRegistry::touch

use super::{CommandExecutor, Executing};
use crate::error::{DiskDBError, Result};
use crate::metrics::Metrics;
use crate::protocol::{Request, Response, EXEC_COMMAND_ID};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The reply to `MULTI` and `WATCH` on a database that has no
/// transactions.
pub(crate) const TRANSACTIONS_NEED_FORMAT2: &str =
    "ERR transactions are not supported by this database: MULTI and WATCH need storage format 2 and this database \
     is in storage format 1 (`diskdb migrate --to 2` converts it)";

/// The reply to a transaction command that did not come from a connection.
const NOT_A_CONNECTION: &str = "ERR MULTI, EXEC, DISCARD, WATCH and UNWATCH apply to network connections only; an \
                                embedded caller runs a transaction with CommandExecutor::transaction";

/// What an `EXEC` did.
#[derive(Debug, Clone, PartialEq)]
pub enum TransactionOutcome {
    /// Every command ran, in order; this is the reply of each. An error
    /// reply is that command's alone: the others took effect.
    Executed(Vec<Response>),
    /// Nothing ran: a watched key was written, or expired, after it was
    /// watched.
    Aborted,
}

/// Set when a watched key is written.
#[derive(Default)]
struct WatchFlag {
    dirty: AtomicBool,
}

#[derive(Default)]
struct Watched {
    /// The watches of each watched key.
    by_key: HashMap<String, Vec<Arc<WatchFlag>>>,
    /// Watches that hold at least one key.
    clients: usize,
}

/// Which connection watches which key. One per executor.
pub(crate) struct WatchRegistry {
    watched: Mutex<Watched>,
    /// The number of watched keys, for the check that costs a write
    /// command nothing while nobody watches.
    keys: AtomicUsize,
    /// True once any key has been watched. From then on every write
    /// command keeps the names of its keys to mark them afterwards.
    ever: AtomicBool,
    metrics: Arc<Metrics>,
}

impl WatchRegistry {
    pub(crate) fn new(metrics: Arc<Metrics>) -> WatchRegistry {
        WatchRegistry {
            watched: Mutex::new(Watched::default()),
            keys: AtomicUsize::new(0),
            ever: AtomicBool::new(false),
            metrics,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Watched> {
        self.watched.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publish(&self, watched: &Watched) {
        self.keys.store(watched.by_key.len(), Ordering::SeqCst);
        self.metrics.set_watch_counts(watched.by_key.len(), watched.clients);
    }

    /// True once any key has ever been watched.
    pub(crate) fn ever_used(&self) -> bool {
        self.ever.load(Ordering::SeqCst)
    }

    /// True if any key is watched now.
    pub(crate) fn any(&self) -> bool {
        self.keys.load(Ordering::SeqCst) > 0
    }

    /// Mark the watches of `keys`: the keys were written.
    pub(crate) fn touch<K: AsRef<str>>(&self, keys: &[K]) {
        if keys.is_empty() || !self.any() {
            return;
        }
        let watched = self.lock();
        for key in keys {
            if let Some(flags) = watched.by_key.get(key.as_ref()) {
                for flag in flags {
                    flag.dirty.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// Mark every watch: something was written and it is not known where.
    pub(crate) fn touch_all(&self) {
        if !self.any() {
            return;
        }
        let watched = self.lock();
        for flag in watched.by_key.values().flatten() {
            flag.dirty.store(true, Ordering::SeqCst);
        }
    }

    /// The number of keys watched by at least one connection.
    pub(crate) fn watched_keys(&self) -> usize {
        self.keys.load(Ordering::SeqCst)
    }
}

/// The keys one connection watches. Dropping it forgets them.
pub struct Watch {
    registry: Arc<WatchRegistry>,
    flag: Arc<WatchFlag>,
    /// Each watched key, and whether an expired value lay there when it
    /// was watched: such a key has not changed by still being expired.
    keys: HashMap<String, bool>,
}

impl Watch {
    /// True if a watched key has been written since it was watched.
    pub fn is_dirty(&self) -> bool {
        self.flag.dirty.load(Ordering::SeqCst)
    }

    /// The number of keys watched.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let mut watched = self.registry.lock();
        for key in self.keys.keys() {
            if let Some(flags) = watched.by_key.get_mut(key) {
                flags.retain(|flag| !Arc::ptr_eq(flag, &self.flag));
                if flags.is_empty() {
                    watched.by_key.remove(key);
                }
            }
        }
        watched.clients = watched.clients.saturating_sub(1);
        self.registry.publish(&watched);
    }
}

impl CommandExecutor {
    /// True if this executor's database can run transactions. A database
    /// in storage format 1 cannot: its commands write in several steps,
    /// which cannot be made one.
    pub fn supports_transactions(&self) -> bool {
        self.storage.command_engine().is_some()
    }

    /// The number of keys that connections are watching.
    pub fn watched_keys(&self) -> usize {
        self.watches.watched_keys()
    }

    /// `WATCH`: add `keys` to `watch`, the keys one connection watches
    /// (`None` if it watches none yet). From now on a write to one of them
    /// through this executor, or its expiry, makes
    /// [`CommandExecutor::transaction`] with this watch run nothing.
    pub fn watch(&self, watch: &mut Option<Watch>, keys: &[String]) -> Result<()> {
        let Some(engine) = self.storage.command_engine() else {
            return Err(DiskDBError::Command(TRANSACTIONS_NEED_FORMAT2.to_string()));
        };
        let now = self.clock.now_ms();
        // Every key is looked at before any is watched, so that a refused
        // key (a reserved one) leaves nothing behind.
        let mut expired = Vec::with_capacity(keys.len());
        for key in keys {
            expired.push(engine.holds_expired(key, now)?);
        }
        let registry = &self.watches;
        registry.ever.store(true, Ordering::SeqCst);
        let watch = watch.get_or_insert_with(|| Watch {
            registry: registry.clone(),
            flag: Arc::new(WatchFlag::default()),
            keys: HashMap::new(),
        });
        let mut watched = registry.lock();
        if watch.keys.is_empty() && !keys.is_empty() {
            watched.clients += 1;
        }
        for (key, expired) in keys.iter().zip(expired) {
            if watch.keys.contains_key(key) {
                continue;
            }
            watch.keys.insert(key.clone(), expired);
            watched.by_key.entry(key.clone()).or_default().push(watch.flag.clone());
        }
        registry.publish(&watched);
        Ok(())
    }

    /// The reply to a transaction command that reached the executor
    /// instead of a connection's session.
    pub(super) fn transaction_command_outside_a_connection() -> Response {
        Response::Error(NOT_A_CONNECTION.to_string())
    }

    /// Run `requests` as one transaction: `MULTI`, the requests, `EXEC`.
    ///
    /// With a `watch`, nothing runs if one of its keys was written or
    /// expired since it was watched; the watch is forgotten either way.
    ///
    /// While the transaction runs, no other command does. Each request
    /// sees what the ones before it did. A request that answers with an
    /// error (a wrong type, say) has no effect and does not stop the
    /// others. What the requests change is written at once, atomically,
    /// when the last has run; an `Err` (an I/O error, a damaged record)
    /// means that nothing was written.
    ///
    /// Every request sees the same time: the clock is read once.
    pub async fn transaction(&self, requests: Vec<Request>, watch: Option<Watch>) -> Result<TransactionOutcome> {
        let summary = self.metrics.summary_of(&Request::Exec);
        let started = Instant::now();
        let result = self.transaction_counted(requests, watch).await;
        match &result {
            Ok(TransactionOutcome::Executed(replies)) => self.metrics.transaction_executed(replies.len()),
            Ok(TransactionOutcome::Aborted) => self.metrics.transaction_aborted_by_watch(),
            Err(_) => self.metrics.transaction_failed(),
        }
        self.metrics.record(EXEC_COMMAND_ID, started.elapsed(), result.is_err(), summary.as_ref());
        result
    }

    async fn transaction_counted(&self, requests: Vec<Request>, watch: Option<Watch>) -> Result<TransactionOutcome> {
        let _executing = Executing::new(&self.executing);
        let Some(engine) = self.storage.command_engine() else {
            return Err(DiskDBError::Command(TRANSACTIONS_NEED_FORMAT2.to_string()));
        };
        // From here to the end nothing else runs on this executor. The
        // watch is dropped, and so forgotten, before the lock is released.
        let _world = self.world.write().await;
        // Declared after the lock, so dropped just before it is released
        // on every way out of here: it reports how long the lock was held.
        let mut hold = LockHold { metrics: &self.metrics, since: Instant::now(), commands: 0 };
        let now = self.clock.now_ms();
        if let Some(watch) = watch {
            if watch.is_dirty() {
                return Ok(TransactionOutcome::Aborted);
            }
            for (key, expired_when_watched) in &watch.keys {
                if !expired_when_watched && engine.holds_expired(key, now)? {
                    return Ok(TransactionOutcome::Aborted);
                }
            }
        }
        let Some(mut transaction) = engine.begin_transaction(now) else {
            return Err(DiskDBError::Command(TRANSACTIONS_NEED_FORMAT2.to_string()));
        };

        let mut replies = Vec::with_capacity(requests.len());
        let mut written: Vec<String> = Vec::new();
        for request in requests {
            let command = request.command_id();
            let summary = self.metrics.summary_of(&request);
            let started = Instant::now();
            let reply = match request {
                Request::Info => self.info(None),
                Request::InfoSection { section } => self.info(Some(&section)),
                Request::Slowlog { action } => self.metrics.slowlog_reply(action),
                Request::DbSize => Response::Integer(i64::try_from(transaction.key_count()?).unwrap_or(i64::MAX)),
                // A checkpoint of the database would not hold what the
                // transaction has done so far, and is not a quick thing to
                // do while every client waits.
                Request::Backup { .. } => Response::Error(NOT_IN_A_TRANSACTION.to_string()),
                // A walk over the keys reads the database, which does not
                // hold what the transaction has done so far, and `KEYS`
                // is not a quick thing to do while every client waits.
                Request::Scan { .. } | Request::Keys { .. } => Response::Error(NOT_IN_A_TRANSACTION.to_string()),
                // As in Redis: queued like any command, and without effect,
                // since `EXEC` forgets the watched keys anyway.
                Request::Unwatch => Response::Ok,
                Request::Multi | Request::Exec | Request::Discard | Request::Watch { .. } => {
                    Response::Error(NOT_IN_A_TRANSACTION.to_string())
                }
                request => match Self::checked(request) {
                    Err(reply) => reply,
                    Ok(request) => {
                        let keys: Vec<String> = Self::write_keys(&request).into_iter().map(str::to_string).collect();
                        match transaction.execute(request) {
                            Ok(reply) => {
                                if !matches!(reply, Response::Error(_)) {
                                    written.extend(keys);
                                }
                                reply
                            }
                            // The command's own error: it changed nothing,
                            // and the others go on.
                            Err(
                                error @ (DiskDBError::Command(_)
                                | DiskDBError::Protocol(_)
                                | DiskDBError::InvalidCommand(_)),
                            ) => Response::Error(error.to_string()),
                            // Anything else: the transaction is dropped
                            // and nothing is written.
                            Err(error) => return Err(error),
                        }
                    }
                },
            };
            let failed = matches!(reply, Response::Error(_));
            self.metrics.record(command, started.elapsed(), failed, summary.as_ref());
            replies.push(reply);
            hold.commands += 1;
        }
        transaction.commit().await?;
        self.watches.touch(&written);
        Ok(TransactionOutcome::Executed(replies))
    }
}

/// Times how long an `EXEC` holds the world lock exclusively, and reports
/// it when dropped.
struct LockHold<'a> {
    metrics: &'a Metrics,
    since: Instant,
    /// Commands run so far.
    commands: usize,
}

impl Drop for LockHold<'_> {
    fn drop(&mut self) {
        self.metrics.exec_lock_held(self.since.elapsed(), self.commands);
    }
}

/// The reply to a command that cannot run inside a transaction.
pub(crate) const NOT_IN_A_TRANSACTION: &str = "ERR Command not allowed inside a transaction";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_is_marked_by_its_keys_only_and_forgotten_when_dropped() {
        let metrics = Arc::new(Metrics::new());
        let registry = Arc::new(WatchRegistry::new(metrics.clone()));
        let flag = Arc::new(WatchFlag::default());
        let watch = Watch {
            registry: registry.clone(),
            flag: flag.clone(),
            keys: HashMap::from([("a".to_string(), false)]),
        };
        {
            let mut watched = registry.lock();
            watched.by_key.entry("a".to_string()).or_default().push(flag);
            watched.clients = 1;
            registry.publish(&watched);
        }
        assert!(registry.any());
        registry.touch(&["b"]);
        assert!(!watch.is_dirty());
        registry.touch(&["x", "a"]);
        assert!(watch.is_dirty());
        assert_eq!((metrics.transaction_stats().watched_keys, metrics.transaction_stats().watching_clients), (1, 1));
        drop(watch);
        assert!(!registry.any());
        assert_eq!(registry.lock().by_key.len(), 0);
        assert_eq!((metrics.transaction_stats().watched_keys, metrics.transaction_stats().watching_clients), (0, 0));
    }
}
