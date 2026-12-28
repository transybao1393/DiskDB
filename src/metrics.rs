//! What the server counts about itself: `INFO`, the slow log and the
//! metrics endpoint.
//!
//! One [`Metrics`] belongs to each [`CommandExecutor`](crate::commands::CommandExecutor),
//! so everything that shares an executor (a `Database`, the servers made
//! from it) is counted together.
//!
//! Counting must cost a command next to nothing. A command that is not slow
//! takes two readings of the clock and adds to three atomic counters (its
//! calls, its microseconds, one histogram bucket); no lock is taken and
//! nothing is allocated. The arguments a slow-log entry shows are copied to
//! a small buffer on the stack before the command runs, because running it
//! consumes them. Only a command that turns out to be slow takes the lock
//! of the slow log.
//!
//! Nothing here records a key or a value, except the slow log, which keeps
//! the first arguments of each slow command, truncated. The slow log is
//! served by the `SLOWLOG` command only, to authenticated connections; the
//! metrics endpoint, which needs no password, exposes numbers and command
//! names and nothing else.

use crate::protocol::{ArgSink, Request, Response, SlowlogAction, COMMAND_COUNT, COMMAND_NAMES};
use crate::storage::StorageStats;
use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The default of `DISKDB_SLOWLOG_MS`.
pub const DEFAULT_SLOWLOG_MS: u64 = 10;

/// Most entries the slow log keeps; the oldest is dropped for a new one.
pub const SLOWLOG_CAPACITY: usize = 128;

/// Most arguments of a command, counting its name, a slow-log entry shows.
const SUMMARY_ARGS: usize = 8;
/// Most bytes of one argument a slow-log entry shows.
const SUMMARY_ARG_BYTES: usize = 64;
/// Most bytes of all arguments together a slow-log entry shows.
const SUMMARY_BYTES: usize = 256;

/// Buckets of the latency histogram. Bucket `i` counts the commands that
/// took less than 2^i microseconds and at least 2^(i-1); the last counts
/// everything slower than the one before it.
const LATENCY_BUCKETS: usize = 27;

/// The counters of one command, on a cache line of their own so that two
/// commands counted on two cores do not share one.
#[repr(align(64))]
#[derive(Default)]
struct CommandStat {
    calls: AtomicU64,
    usec: AtomicU64,
    errors: AtomicU64,
}

/// One slow command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlowLogEntry {
    /// Rises by one with every entry, and is not reset by `SLOWLOG RESET`.
    pub id: u64,
    /// When the command finished, in seconds since 1970.
    pub unix_time: u64,
    /// How long it took, in microseconds, the wait for a key lock and for
    /// the write included.
    pub micros: u64,
    /// The command name and its first arguments, long ones cut short. The
    /// password of `AUTH` and `HELLO` is never among them.
    pub args: Vec<String>,
}

#[derive(Default)]
struct SlowLog {
    entries: VecDeque<SlowLogEntry>,
    next_id: u64,
}

/// What a server tells its executor's [`Metrics`] about itself, for the
/// `server` and `clients` sections of `INFO`.
#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    /// The address the TCP listener is bound to, if TCP is on.
    pub tcp_addr: Option<std::net::SocketAddr>,
    pub unix_socket: Option<PathBuf>,
    pub max_connections: usize,
    pub tls: bool,
    /// The address of the metrics endpoint, if there is one.
    pub metrics_addr: Option<std::net::SocketAddr>,
}

struct OpsSample {
    at: Instant,
    total: u64,
    per_second: u64,
}

/// The counters of one executor. See the [module](self).
pub struct Metrics {
    started: Instant,
    commands: Box<[CommandStat]>,
    latency: [AtomicU64; LATENCY_BUCKETS],
    /// Error replies that no command was executed for: a request that could
    /// not be decoded, `NOAUTH`, malformed framing.
    other_errors: AtomicU64,
    connections_received: AtomicU64,
    connections_rejected: AtomicU64,
    connected: AtomicU64,
    /// Accepted TCP connections by whether `TCP_NODELAY` is set on them.
    tcp_nodelay_on: AtomicU64,
    tcp_nodelay_off: AtomicU64,
    /// Connections closed because they did not authenticate in time.
    auth_timeouts: AtomicU64,
    /// Connections closed because they spoke HTTP.
    http_rejected: AtomicU64,
    /// Commands at least this slow go to the slow log; 0 switches it off.
    slowlog_threshold_us: AtomicU64,
    slow_commands: AtomicU64,
    slowlog: Mutex<SlowLog>,
    ops: Mutex<OpsSample>,
    server: RwLock<Option<ServerInfo>>,
    /// What the removal of expired keys has done. See [`ExpiryStats`].
    expiry: ExpiryCounters,
    /// What transactions have done. See [`TransactionStats`].
    transactions: TransactionCounters,
}

/// The counters behind [`TransactionStats`].
#[derive(Default)]
struct TransactionCounters {
    executed: AtomicU64,
    commands: AtomicU64,
    aborted_by_watch: AtomicU64,
    discarded_by_errors: AtomicU64,
    discarded: AtomicU64,
    failed: AtomicU64,
    watched_keys: AtomicU64,
    watching_clients: AtomicU64,
    lock_holds: AtomicU64,
    lock_hold_usec: AtomicU64,
    lock_hold_max_usec: AtomicU64,
    lock_holds_slow: AtomicU64,
}

/// What `MULTI`/`EXEC` and `WATCH` have done since the executor was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransactionStats {
    /// `EXEC`s that ran their commands and wrote their changes.
    pub executed: u64,
    /// Commands those transactions ran.
    pub commands: u64,
    /// `EXEC`s that ran nothing because a watched key had been written.
    pub aborted_by_watch: u64,
    /// `EXEC`s answered `EXECABORT` because a command could not be queued.
    pub discarded_by_errors: u64,
    /// Transactions dropped by `DISCARD` or by the connection closing.
    pub discarded: u64,
    /// `EXEC`s that failed as a whole (an I/O error) and wrote nothing.
    pub failed: u64,
    /// Keys watched by at least one connection now.
    pub watched_keys: u64,
    /// Connections that watch at least one key now.
    pub watching_clients: u64,
    /// Times an `EXEC` held the executor's exclusive lock, during which no
    /// other command ran: every `EXEC` that got as far as taking it, those
    /// that then ran nothing because of a `WATCH` included.
    pub lock_holds: u64,
    /// How long the lock was held, all those times together, in
    /// microseconds.
    pub lock_hold_usec: u64,
    /// The longest the lock was held, in microseconds.
    pub lock_hold_max_usec: u64,
    /// Times the lock was held for at least the slow-log threshold. Each
    /// is logged as a warning. Stays 0 while the slow log is off.
    pub lock_holds_slow: u64,
}

/// The counters behind [`ExpiryStats`].
#[derive(Default)]
struct ExpiryCounters {
    sweeper_interval_ms: AtomicU64,
    sweeper_budget: AtomicU64,
    expired_keys: AtomicU64,
    runs: AtomicU64,
    scanned: AtomicU64,
    passes: AtomicU64,
    clock_skips: AtomicU64,
    errors: AtomicU64,
    /// `u64::MAX` until a walk has reached the last key.
    keys_with_expiry: AtomicU64,
}

/// What the removal of expired keys has done since the executor was made:
/// the `expiry` section of `INFO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExpiryStats {
    /// How often the background sweeper runs, in milliseconds; 0 when no
    /// sweeper is running on this executor.
    pub sweeper_interval_ms: u64,
    /// How many keys the sweeper looks at each time it runs.
    pub sweeper_budget: u64,
    /// Expired keys removed by a sweep. A key that a write command found
    /// expired and removed or replaced itself is not counted.
    pub expired_keys: u64,
    /// Sweeps that looked at the keys (those skipped are not counted).
    pub sweep_runs: u64,
    /// Keys those sweeps looked at.
    pub keys_scanned: u64,
    /// Times a walk over the keys reached the last key.
    pub passes: u64,
    /// Sweeps skipped because the system clock had jumped forward.
    pub clock_skips: u64,
    /// Sweeps that failed, and keys a sweep could not remove.
    pub errors: u64,
    /// The number of keys with an expiry time that the last complete walk
    /// left behind; `None` until a walk has reached the last key. Not the
    /// number there is now: keys given a time since are not in it.
    pub keys_with_expiry: Option<u64>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            commands: (0..COMMAND_COUNT).map(|_| CommandStat::default()).collect(),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
            other_errors: AtomicU64::new(0),
            connections_received: AtomicU64::new(0),
            connections_rejected: AtomicU64::new(0),
            connected: AtomicU64::new(0),
            tcp_nodelay_on: AtomicU64::new(0),
            tcp_nodelay_off: AtomicU64::new(0),
            auth_timeouts: AtomicU64::new(0),
            http_rejected: AtomicU64::new(0),
            slowlog_threshold_us: AtomicU64::new(DEFAULT_SLOWLOG_MS * 1000),
            slow_commands: AtomicU64::new(0),
            slowlog: Mutex::new(SlowLog::default()),
            ops: Mutex::new(OpsSample { at: now, total: 0, per_second: 0 }),
            server: RwLock::new(None),
            expiry: ExpiryCounters { keys_with_expiry: AtomicU64::new(u64::MAX), ..ExpiryCounters::default() },
            transactions: TransactionCounters::default(),
        }
    }

    // -- key expiry ----------------------------------------------------------

    /// Called when a sweeper starts on this executor (with what it was
    /// told) and when it stops (with zeros).
    pub(crate) fn set_sweeper(&self, interval: Duration, budget: usize) {
        self.expiry.sweeper_interval_ms.store(u64::try_from(interval.as_millis()).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.expiry.sweeper_budget.store(budget as u64, Ordering::Relaxed);
    }

    /// One sweep looked at `scanned` keys and removed `removed` of them.
    pub(crate) fn sweep_ran(&self, scanned: u64, removed: u64) {
        self.expiry.runs.fetch_add(1, Ordering::Relaxed);
        self.expiry.scanned.fetch_add(scanned, Ordering::Relaxed);
        self.expiry.expired_keys.fetch_add(removed, Ordering::Relaxed);
    }

    /// A walk over the keys reached the last key and left `keys_with_expiry`
    /// keys with an expiry time behind.
    pub(crate) fn sweep_pass_finished(&self, keys_with_expiry: u64) {
        self.expiry.passes.fetch_add(1, Ordering::Relaxed);
        self.expiry.keys_with_expiry.store(keys_with_expiry.min(u64::MAX - 1), Ordering::Relaxed);
    }

    /// A sweep was skipped because the system clock had jumped forward.
    pub(crate) fn sweep_skipped_for_the_clock(&self) {
        self.expiry.clock_skips.fetch_add(1, Ordering::Relaxed);
    }

    /// A sweep failed, or could not remove a key.
    pub(crate) fn sweep_failed(&self) {
        self.expiry.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// What the removal of expired keys has done.
    // -- transactions --------------------------------------------------------

    /// What transactions have done since the executor was made.
    pub fn transaction_stats(&self) -> TransactionStats {
        let counters = &self.transactions;
        TransactionStats {
            executed: counters.executed.load(Ordering::Relaxed),
            commands: counters.commands.load(Ordering::Relaxed),
            aborted_by_watch: counters.aborted_by_watch.load(Ordering::Relaxed),
            discarded_by_errors: counters.discarded_by_errors.load(Ordering::Relaxed),
            discarded: counters.discarded.load(Ordering::Relaxed),
            failed: counters.failed.load(Ordering::Relaxed),
            watched_keys: counters.watched_keys.load(Ordering::Relaxed),
            watching_clients: counters.watching_clients.load(Ordering::Relaxed),
            lock_holds: counters.lock_holds.load(Ordering::Relaxed),
            lock_hold_usec: counters.lock_hold_usec.load(Ordering::Relaxed),
            lock_hold_max_usec: counters.lock_hold_max_usec.load(Ordering::Relaxed),
            lock_holds_slow: counters.lock_holds_slow.load(Ordering::Relaxed),
        }
    }

    /// An `EXEC` held the exclusive lock for `held` while it ran
    /// `commands` commands. At or above the slow-log threshold the hold is
    /// counted as slow and logged: it is how long every other client was
    /// kept waiting.
    pub(crate) fn exec_lock_held(&self, held: Duration, commands: usize) {
        let micros = u64::try_from(held.as_micros()).unwrap_or(u64::MAX);
        let counters = &self.transactions;
        counters.lock_holds.fetch_add(1, Ordering::Relaxed);
        counters.lock_hold_usec.fetch_add(micros, Ordering::Relaxed);
        counters.lock_hold_max_usec.fetch_max(micros, Ordering::Relaxed);
        let threshold = self.slowlog_threshold_us.load(Ordering::Relaxed);
        if threshold != 0 && micros >= threshold {
            counters.lock_holds_slow.fetch_add(1, Ordering::Relaxed);
            log::warn!(
                "EXEC held the exclusive lock for {}.{:03} ms while it ran {} command(s): no other command ran \
                 meanwhile (DISKDB_SLOWLOG_MS={})",
                micros / 1000,
                micros % 1000,
                commands,
                threshold / 1000
            );
        }
    }

    /// An `EXEC` ran `commands` commands and wrote their changes.
    pub(crate) fn transaction_executed(&self, commands: usize) {
        self.transactions.executed.fetch_add(1, Ordering::Relaxed);
        self.transactions.commands.fetch_add(commands as u64, Ordering::Relaxed);
    }

    /// An `EXEC` ran nothing because a watched key had been written.
    pub(crate) fn transaction_aborted_by_watch(&self) {
        self.transactions.aborted_by_watch.fetch_add(1, Ordering::Relaxed);
    }

    /// An `EXEC` was answered `EXECABORT`.
    pub(crate) fn transaction_discarded_by_errors(&self) {
        self.transactions.discarded_by_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// A transaction was dropped by `DISCARD` or by its connection closing.
    pub(crate) fn transaction_discarded(&self) {
        self.transactions.discarded.fetch_add(1, Ordering::Relaxed);
    }

    /// An `EXEC` failed as a whole.
    pub(crate) fn transaction_failed(&self) {
        self.transactions.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// How many keys are watched, and by how many connections.
    pub(crate) fn set_watch_counts(&self, keys: usize, clients: usize) {
        self.transactions.watched_keys.store(keys as u64, Ordering::Relaxed);
        self.transactions.watching_clients.store(clients as u64, Ordering::Relaxed);
    }

    /// What the removal of expired keys has done.
    pub fn expiry_stats(&self) -> ExpiryStats {
        let expiry = &self.expiry;
        ExpiryStats {
            sweeper_interval_ms: expiry.sweeper_interval_ms.load(Ordering::Relaxed),
            sweeper_budget: expiry.sweeper_budget.load(Ordering::Relaxed),
            expired_keys: expiry.expired_keys.load(Ordering::Relaxed),
            sweep_runs: expiry.runs.load(Ordering::Relaxed),
            keys_scanned: expiry.scanned.load(Ordering::Relaxed),
            passes: expiry.passes.load(Ordering::Relaxed),
            clock_skips: expiry.clock_skips.load(Ordering::Relaxed),
            errors: expiry.errors.load(Ordering::Relaxed),
            keys_with_expiry: match expiry.keys_with_expiry.load(Ordering::Relaxed) {
                u64::MAX => None,
                count => Some(count),
            },
        }
    }

    // -- settings ----------------------------------------------------------

    /// Commands that take at least `threshold` are logged and kept in the
    /// slow log. A zero threshold switches the slow log off.
    pub fn set_slowlog_threshold(&self, threshold: Duration) {
        let micros = u64::try_from(threshold.as_micros()).unwrap_or(u64::MAX);
        self.slowlog_threshold_us.store(micros, Ordering::Relaxed);
    }

    /// The slow-log threshold; zero when the slow log is off.
    pub fn slowlog_threshold(&self) -> Duration {
        Duration::from_micros(self.slowlog_threshold_us.load(Ordering::Relaxed))
    }

    /// Called by a server once its listeners are bound.
    pub fn set_server_info(&self, info: ServerInfo) {
        *self.server.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(info);
    }

    // -- the hot path ------------------------------------------------------

    /// The first arguments of `request`, for a slow-log entry, if the slow
    /// log is on. Taken before the command runs.
    #[inline]
    pub(crate) fn summary_of(&self, request: &Request) -> Option<ArgSummary> {
        if self.slowlog_threshold_us.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut summary = ArgSummary::new();
        request.visit_args(false, &mut summary);
        Some(summary)
    }

    /// Count one executed command.
    #[inline]
    pub(crate) fn record(&self, command: usize, elapsed: Duration, failed: bool, summary: Option<&ArgSummary>) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        let stat = &self.commands[command];
        stat.calls.fetch_add(1, Ordering::Relaxed);
        stat.usec.fetch_add(micros, Ordering::Relaxed);
        if failed {
            stat.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.latency[latency_bucket(micros)].fetch_add(1, Ordering::Relaxed);
        let threshold = self.slowlog_threshold_us.load(Ordering::Relaxed);
        if threshold != 0 && micros >= threshold {
            if let Some(summary) = summary {
                self.record_slow(micros, summary);
            }
        }
    }

    #[cold]
    fn record_slow(&self, micros: u64, summary: &ArgSummary) {
        let args = summary.to_args();
        log::warn!(
            "Slow command: {} took {}.{:03} ms (DISKDB_SLOWLOG_MS={})",
            args.join(" "),
            micros / 1000,
            micros % 1000,
            self.slowlog_threshold_us.load(Ordering::Relaxed) / 1000
        );
        self.slow_commands.fetch_add(1, Ordering::Relaxed);
        let mut log = self.slowlog.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = log.next_id;
        log.next_id += 1;
        if log.entries.len() >= SLOWLOG_CAPACITY {
            log.entries.pop_front();
        }
        log.entries.push_back(SlowLogEntry { id, unix_time: unix_now().as_secs(), micros, args });
    }

    /// Count a command that a serve loop answered itself (`AUTH`, `QUIT`, a
    /// refused `HELLO`), which the executor never saw.
    pub(crate) fn record_answered(&self, command: usize, failed: bool) {
        let stat = &self.commands[command];
        stat.calls.fetch_add(1, Ordering::Relaxed);
        if failed {
            stat.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Count an error reply that belongs to no executed command.
    pub(crate) fn record_error_reply(&self) {
        self.other_errors.fetch_add(1, Ordering::Relaxed);
    }

    // -- connections -------------------------------------------------------

    /// A server accepted a TCP connection; `nodelay` is what the socket
    /// reports for `TCP_NODELAY` after the server asked for it.
    pub(crate) fn tcp_connection_accepted(&self, nodelay: bool) {
        let counter = if nodelay { &self.tcp_nodelay_on } else { &self.tcp_nodelay_off };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// How many accepted TCP connections had `TCP_NODELAY` set, and how
    /// many did not. The second number is 0 unless the operating system
    /// refused the option. For tests of the servers.
    #[doc(hidden)]
    pub fn tcp_nodelay_counts(&self) -> (u64, u64) {
        (self.tcp_nodelay_on.load(Ordering::Relaxed), self.tcp_nodelay_off.load(Ordering::Relaxed))
    }

    /// A connection was closed because it had not authenticated by its
    /// deadline (`DISKDB_AUTH_TIMEOUT`).
    pub(crate) fn auth_timed_out(&self) {
        self.auth_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Connections closed because they had not authenticated in time.
    pub fn auth_timeouts(&self) -> u64 {
        self.auth_timeouts.load(Ordering::Relaxed)
    }

    /// A connection was closed because it sent an HTTP request.
    pub(crate) fn http_request_rejected(&self) {
        self.http_rejected.fetch_add(1, Ordering::Relaxed);
    }

    /// Connections closed because they sent an HTTP request.
    pub fn rejected_http_requests(&self) -> u64 {
        self.http_rejected.load(Ordering::Relaxed)
    }

    /// Count an accepted connection.
    pub(crate) fn connection_received(&self) {
        self.connections_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a connection that was closed on accept because the connection
    /// limit was reached.
    pub(crate) fn connection_rejected(&self) {
        self.connections_rejected.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a connection as open until the returned value is dropped.
    pub(crate) fn connection_opened(self: &std::sync::Arc<Self>) -> ConnectedGuard {
        self.connected.fetch_add(1, Ordering::Relaxed);
        ConnectedGuard(self.clone())
    }

    // -- reading -----------------------------------------------------------

    /// How long this executor has existed.
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Connections open now.
    pub fn connected_clients(&self) -> u64 {
        self.connected.load(Ordering::Relaxed)
    }

    /// Connections accepted so far, those rejected at the limit included.
    pub fn total_connections_received(&self) -> u64 {
        self.connections_received.load(Ordering::Relaxed)
    }

    /// Connections closed on accept because the limit was reached.
    pub fn rejected_connections(&self) -> u64 {
        self.connections_rejected.load(Ordering::Relaxed)
    }

    /// Commands executed or answered so far.
    pub fn total_commands_processed(&self) -> u64 {
        self.commands.iter().map(|stat| stat.calls.load(Ordering::Relaxed)).sum()
    }

    /// Error replies sent so far, of any kind.
    pub fn total_error_replies(&self) -> u64 {
        self.other_errors.load(Ordering::Relaxed)
            + self.commands.iter().map(|stat| stat.errors.load(Ordering::Relaxed)).sum::<u64>()
    }

    /// Calls, total microseconds and error replies of one command, by its
    /// lower-case name (`get`, `json.set`). `None` for an unknown name.
    pub fn command_stats(&self, name: &str) -> Option<(u64, u64, u64)> {
        let index = COMMAND_NAMES.iter().position(|known| *known == name)?;
        let stat = &self.commands[index];
        Some((
            stat.calls.load(Ordering::Relaxed),
            stat.usec.load(Ordering::Relaxed),
            stat.errors.load(Ordering::Relaxed),
        ))
    }

    /// Commands that reached the slow-log threshold so far.
    pub fn slow_commands(&self) -> u64 {
        self.slow_commands.load(Ordering::Relaxed)
    }

    /// The newest entries of the slow log, newest first: all, or `count`.
    pub fn slowlog_entries(&self, count: Option<usize>) -> Vec<SlowLogEntry> {
        let log = self.slowlog.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        log.entries.iter().rev().take(count.unwrap_or(usize::MAX)).cloned().collect()
    }

    /// The number of entries in the slow log.
    pub fn slowlog_len(&self) -> usize {
        self.slowlog.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entries.len()
    }

    /// Empty the slow log. Entry IDs go on from where they were.
    pub fn slowlog_reset(&self) {
        self.slowlog.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entries.clear();
    }

    /// The reply to a `SLOWLOG` command, in the shapes Redis uses: for
    /// `GET`, one array per entry of its ID, its time, its microseconds,
    /// the array of its arguments, and the client's address and name,
    /// which are always empty here.
    pub(crate) fn slowlog_reply(&self, action: SlowlogAction) -> Response {
        match action {
            SlowlogAction::Len => Response::Integer(self.slowlog_len() as i64),
            SlowlogAction::Reset => {
                self.slowlog_reset();
                Response::Ok
            }
            SlowlogAction::Get { count } => {
                let text = |value: String| Response::String(Some(value));
                Response::Array(
                    self.slowlog_entries(count)
                        .into_iter()
                        .map(|entry| {
                            Response::Array(vec![
                                Response::Integer(entry.id as i64),
                                Response::Integer(entry.unix_time as i64),
                                Response::Integer(entry.micros as i64),
                                Response::Array(entry.args.into_iter().map(text).collect()),
                                text(String::new()),
                                text(String::new()),
                            ])
                        })
                        .collect(),
                )
            }
        }
    }

    /// Commands per second: the average over the time since the rate was
    /// last taken, and it is taken again whenever it is read at least 0.9
    /// seconds after that. Read once a second it is the rate of the last
    /// second; read every 15 seconds by a scraper, that of the last 15.
    /// Nothing runs between reads, so the first read after a long silence
    /// averages over all of it.
    pub fn ops_per_second(&self) -> u64 {
        let mut sample = self.ops.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let elapsed = sample.at.elapsed();
        if elapsed >= Duration::from_millis(900) {
            let total = self.total_commands_processed();
            let done = total.saturating_sub(sample.total);
            sample.per_second = (done as f64 / elapsed.as_secs_f64()).round() as u64;
            sample.total = total;
            sample.at = Instant::now();
        }
        sample.per_second
    }

    /// The count of each latency bucket, and the bucket's upper bound in
    /// microseconds (`None` for the last, which has none).
    fn latency_buckets(&self) -> Vec<(Option<u64>, u64)> {
        self.latency
            .iter()
            .enumerate()
            .map(|(index, count)| {
                let bound = if index + 1 < LATENCY_BUCKETS { Some(1u64 << index) } else { None };
                (bound, count.load(Ordering::Relaxed))
            })
            .collect()
    }

    /// The latency below which `fraction` of all commands finished, as the
    /// upper bound of the histogram bucket it falls in, in microseconds: an
    /// overestimate by less than a factor of two. 0 before any command.
    pub fn latency_quantile_usec(&self, fraction: f64) -> u64 {
        let buckets = self.latency_buckets();
        let total: u64 = buckets.iter().map(|(_, count)| count).sum();
        if total == 0 {
            return 0;
        }
        let wanted = ((total as f64 * fraction).ceil() as u64).clamp(1, total);
        let mut seen = 0;
        let mut last_bound = 0;
        for (bound, count) in buckets {
            seen += count;
            // The last bucket has no bound: report twice the one before it.
            last_bound = bound.unwrap_or(last_bound * 2);
            if seen >= wanted {
                break;
            }
        }
        last_bound
    }

    // -- INFO --------------------------------------------------------------

    /// The text of `INFO [section]`, in Redis's format: `# Section` lines
    /// and `key:value` lines, each ended by CRLF. An unknown section gives
    /// an empty text, as in Redis.
    pub fn info(&self, section: Option<&str>, storage: &StorageStats) -> String {
        let section = section.map(|name| name.to_ascii_lowercase());
        let wanted = |name: &str| match section.as_deref() {
            None | Some("all") | Some("default") | Some("everything") => true,
            Some(asked) => asked == name,
        };
        let mut out = String::new();
        let begin = |out: &mut String, title: &str| {
            if !out.is_empty() {
                out.push_str("\r\n");
            }
            let _ = write!(out, "# {}\r\n", title);
        };
        macro_rules! line {
            ($out:expr, $key:expr, $value:expr) => {
                let _ = write!($out, "{}:{}\r\n", $key, $value);
            };
        }

        if wanted("server") {
            let server = self.server.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().unwrap_or_default();
            let uptime = self.uptime().as_secs();
            begin(&mut out, "Server");
            line!(out, "server", "diskdb");
            line!(out, "version", env!("CARGO_PKG_VERSION"));
            line!(out, "os", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH));
            line!(out, "process_id", std::process::id());
            line!(out, "uptime_in_seconds", uptime);
            line!(out, "uptime_in_days", uptime / 86_400);
            line!(out, "engine", storage.engine);
            line!(out, "storage_format", storage.storage_format.map_or("unknown".to_string(), |format| format.to_string()));
            line!(out, "sync_mode", storage.sync_mode.unwrap_or("unknown"));
            line!(out, "tcp_port", server.tcp_addr.map_or(0, |addr| addr.port()));
            line!(out, "bind_address", server.tcp_addr.map_or(String::new(), |addr| addr.ip().to_string()));
            line!(out, "unix_socket", server.unix_socket.as_ref().map_or(String::new(), |path| path.display().to_string()));
            line!(out, "tls", u8::from(server.tls));
            line!(out, "metrics_port", server.metrics_addr.map_or(0, |addr| addr.port()));
        }
        if wanted("clients") {
            let server = self.server.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().unwrap_or_default();
            begin(&mut out, "Clients");
            line!(out, "connected_clients", self.connected_clients());
            line!(out, "maxclients", server.max_connections);
            line!(out, "rejected_connections", self.rejected_connections());
            line!(out, "auth_timeout_connections", self.auth_timeouts());
            line!(out, "rejected_http_requests", self.rejected_http_requests());
        }
        if wanted("memory") {
            let rss = resident_memory_bytes().unwrap_or(0);
            begin(&mut out, "Memory");
            line!(out, "used_memory_rss", rss);
            line!(out, "used_memory_rss_human", human_bytes(rss));
        }
        if wanted("persistence") {
            begin(&mut out, "Persistence");
            line!(out, "sync_mode", storage.sync_mode.unwrap_or("unknown"));
            if let Some(wal) = &storage.wal_sync {
                let age = match wal.last_sync_unix_ms {
                    0 => -1,
                    at => (unix_now().as_millis() as u64).saturating_sub(at) as i64 / 1000,
                };
                line!(out, "wal_seconds_since_last_sync", age);
                line!(out, "wal_last_sync_time", wal.last_sync_unix_ms / 1000);
                line!(out, "wal_unsynced_writes", u8::from(wal.unsynced_writes));
                line!(out, "wal_syncs", wal.syncs);
                line!(out, "wal_sync_failures", wal.failures);
            }
            if let Some(backup) = &storage.backup {
                line!(out, "last_backup_time", backup.last_success_unix);
                line!(
                    out,
                    "last_backup_status",
                    match backup.last_ok {
                        None => "none",
                        Some(true) => "ok",
                        Some(false) => "err",
                    }
                );
                line!(out, "backups_completed", backup.completed);
                line!(out, "backups_failed", backup.failed);
                line!(out, "backup_in_progress", u8::from(backup.in_progress));
            }
        }
        if wanted("stats") {
            begin(&mut out, "Stats");
            line!(out, "total_connections_received", self.total_connections_received());
            line!(out, "total_commands_processed", self.total_commands_processed());
            line!(out, "instantaneous_ops_per_sec", self.ops_per_second());
            line!(out, "total_error_replies", self.total_error_replies());
            line!(out, "rejected_connections", self.rejected_connections());
            line!(out, "latency_p50_usec", self.latency_quantile_usec(0.50));
            line!(out, "latency_p99_usec", self.latency_quantile_usec(0.99));
            line!(out, "latency_p999_usec", self.latency_quantile_usec(0.999));
            line!(out, "slowlog_threshold_ms", self.slowlog_threshold_us.load(Ordering::Relaxed) / 1000);
            line!(out, "slowlog_len", self.slowlog_len());
            line!(out, "slow_commands", self.slow_commands());
            line!(out, "expired_keys", self.expiry_stats().expired_keys);
        }
        if wanted("expiry") {
            let expiry = self.expiry_stats();
            begin(&mut out, "Expiry");
            line!(out, "expire_sweeper", if expiry.sweeper_interval_ms > 0 { "on" } else { "off" });
            line!(out, "expire_sweep_interval_ms", expiry.sweeper_interval_ms);
            line!(out, "expire_sweep_budget", expiry.sweeper_budget);
            line!(out, "expired_keys", expiry.expired_keys);
            line!(out, "expire_sweep_runs", expiry.sweep_runs);
            line!(out, "expire_sweep_keys_scanned", expiry.keys_scanned);
            line!(out, "expire_sweep_passes", expiry.passes);
            line!(out, "expire_sweep_skipped_clock_jumps", expiry.clock_skips);
            line!(out, "expire_sweep_errors", expiry.errors);
            line!(out, "keys_with_expiry_at_last_pass", expiry.keys_with_expiry.map_or(-1, |count| i64::try_from(count).unwrap_or(i64::MAX)));
        }
        if wanted("transactions") {
            let transactions = self.transaction_stats();
            begin(&mut out, "Transactions");
            line!(out, "transactions_executed", transactions.executed);
            line!(out, "transaction_commands_executed", transactions.commands);
            line!(out, "transactions_aborted_by_watch", transactions.aborted_by_watch);
            line!(out, "transactions_discarded_by_errors", transactions.discarded_by_errors);
            line!(out, "transactions_discarded", transactions.discarded);
            line!(out, "transactions_failed", transactions.failed);
            line!(out, "watched_keys", transactions.watched_keys);
            line!(out, "watching_clients", transactions.watching_clients);
            line!(out, "exec_lock_holds", transactions.lock_holds);
            line!(out, "exec_lock_hold_usec_total", transactions.lock_hold_usec);
            line!(out, "exec_lock_hold_usec_max", transactions.lock_hold_max_usec);
            line!(out, "exec_lock_holds_slow", transactions.lock_holds_slow);
        }
        if wanted("commandstats") {
            begin(&mut out, "Commandstats");
            for (name, stat) in COMMAND_NAMES.iter().zip(self.commands.iter()) {
                let calls = stat.calls.load(Ordering::Relaxed);
                if calls == 0 {
                    continue;
                }
                let usec = stat.usec.load(Ordering::Relaxed);
                let _ = write!(
                    out,
                    "cmdstat_{}:calls={},usec={},usec_per_call={:.2},rejected_calls=0,failed_calls={}\r\n",
                    name,
                    calls,
                    usec,
                    usec as f64 / calls as f64,
                    stat.errors.load(Ordering::Relaxed)
                );
            }
        }
        if wanted("storage") || section.as_deref() == Some("keyspace") {
            begin(&mut out, "Storage");
            line!(out, "engine", storage.engine);
            line!(out, "storage_format", storage.storage_format.map_or("unknown".to_string(), |format| format.to_string()));
            for gauge in &storage.gauges {
                line!(out, gauge.name, gauge.value);
            }
        }
        out
    }

    // -- the metrics endpoint ----------------------------------------------

    /// Everything above as Prometheus text (exposition format 0.0.4). Holds
    /// numbers and command names; never a key, a value or a slow-log entry.
    pub fn prometheus(&self, storage: &StorageStats) -> String {
        let server = self.server.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().unwrap_or_default();
        let mut out = String::with_capacity(8 * 1024);
        fn metric(out: &mut String, name: &str, kind: &str, help: &str, value: impl fmt::Display) {
            let _ = write!(out, "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}\n");
        }
        fn family(out: &mut String, name: &str, kind: &str, help: &str) {
            let _ = write!(out, "# HELP {name} {help}\n# TYPE {name} {kind}\n");
        }

        family(&mut out, "diskdb_info", "gauge", "Constant 1, labelled with the version, storage format and sync mode.");
        let _ = writeln!(
            out,
            "diskdb_info{{version=\"{}\",engine=\"{}\",storage_format=\"{}\",sync_mode=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION"),
            storage.engine,
            storage.storage_format.map_or("unknown".to_string(), |format| format.to_string()),
            storage.sync_mode.unwrap_or("unknown"),
        );
        metric(&mut out, "diskdb_uptime_seconds", "gauge", "Seconds since the server started.", self.uptime().as_secs());
        metric(&mut out, "diskdb_connected_clients", "gauge", "Client connections open now.", self.connected_clients());
        metric(&mut out, "diskdb_max_clients", "gauge", "The connection limit (DISKDB_MAX_CONNECTIONS).", server.max_connections);
        metric(
            &mut out,
            "diskdb_connections_received_total",
            "counter",
            "Connections accepted, those rejected at the limit included.",
            self.total_connections_received(),
        );
        metric(
            &mut out,
            "diskdb_connections_rejected_total",
            "counter",
            "Connections closed on accept because the connection limit was reached.",
            self.rejected_connections(),
        );
        metric(
            &mut out,
            "diskdb_commands_processed_total",
            "counter",
            "Commands executed or answered.",
            self.total_commands_processed(),
        );
        metric(&mut out, "diskdb_error_replies_total", "counter", "Error replies sent, of any kind.", self.total_error_replies());
        metric(
            &mut out,
            "diskdb_ops_per_second",
            "gauge",
            "Commands per second, averaged over the time since this was last read (at least a second).",
            self.ops_per_second(),
        );

        let active: Vec<(&str, u64, u64, u64)> = COMMAND_NAMES
            .iter()
            .zip(self.commands.iter())
            .map(|(name, stat)| {
                (
                    *name,
                    stat.calls.load(Ordering::Relaxed),
                    stat.usec.load(Ordering::Relaxed),
                    stat.errors.load(Ordering::Relaxed),
                )
            })
            .filter(|(_, calls, _, _)| *calls > 0)
            .collect();
        family(&mut out, "diskdb_command_calls_total", "counter", "Calls of each command.");
        for (name, calls, _, _) in &active {
            let _ = writeln!(out, "diskdb_command_calls_total{{cmd=\"{}\"}} {}", name, calls);
        }
        family(&mut out, "diskdb_command_seconds_total", "counter", "Time spent executing each command.");
        for (name, _, usec, _) in &active {
            let _ = writeln!(out, "diskdb_command_seconds_total{{cmd=\"{}\"}} {}", name, seconds(*usec));
        }
        family(&mut out, "diskdb_command_errors_total", "counter", "Error replies of each command.");
        for (name, _, _, errors) in &active {
            let _ = writeln!(out, "diskdb_command_errors_total{{cmd=\"{}\"}} {}", name, errors);
        }

        family(&mut out, "diskdb_command_duration_seconds", "histogram", "How long executed commands took, all commands together.");
        let mut cumulative = 0;
        for (bound, count) in self.latency_buckets() {
            cumulative += count;
            match bound {
                Some(micros) => {
                    let _ = writeln!(out, "diskdb_command_duration_seconds_bucket{{le=\"{}\"}} {}", seconds(micros), cumulative);
                }
                None => {
                    let _ = writeln!(out, "diskdb_command_duration_seconds_bucket{{le=\"+Inf\"}} {}", cumulative);
                }
            }
        }
        let total_usec: u64 = self.commands.iter().map(|stat| stat.usec.load(Ordering::Relaxed)).sum();
        let _ = writeln!(out, "diskdb_command_duration_seconds_sum {}", seconds(total_usec));
        let _ = writeln!(out, "diskdb_command_duration_seconds_count {}", cumulative);

        metric(
            &mut out,
            "diskdb_slowlog_threshold_seconds",
            "gauge",
            "Commands at least this slow are logged (DISKDB_SLOWLOG_MS); 0 when the slow log is off.",
            seconds(self.slowlog_threshold_us.load(Ordering::Relaxed)),
        );
        metric(&mut out, "diskdb_slow_commands_total", "counter", "Commands that reached the slow-log threshold.", self.slow_commands());
        metric(
            &mut out,
            "diskdb_process_resident_memory_bytes",
            "gauge",
            "Resident set size of the server process.",
            resident_memory_bytes().unwrap_or(0),
        );

        let expiry = self.expiry_stats();
        metric(
            &mut out,
            "diskdb_expire_sweeper_enabled",
            "gauge",
            "1 while the background sweeper that removes expired keys is running, else 0.",
            u8::from(expiry.sweeper_interval_ms > 0),
        );
        metric(
            &mut out,
            "diskdb_expired_keys_total",
            "counter",
            "Expired keys removed by the sweeper. Keys that a write command found expired and replaced are not counted.",
            expiry.expired_keys,
        );
        metric(&mut out, "diskdb_expire_sweep_runs_total", "counter", "Times the sweeper looked at keys.", expiry.sweep_runs);
        metric(
            &mut out,
            "diskdb_expire_sweep_keys_scanned_total",
            "counter",
            "Keys the sweeper looked at.",
            expiry.keys_scanned,
        );
        metric(
            &mut out,
            "diskdb_expire_sweep_passes_total",
            "counter",
            "Times the sweeper's walk over the keys reached the last key.",
            expiry.passes,
        );
        metric(
            &mut out,
            "diskdb_expire_sweep_clock_skips_total",
            "counter",
            "Sweeps skipped because the system clock had jumped forward. While this rises no expired key is removed.",
            expiry.clock_skips,
        );
        metric(
            &mut out,
            "diskdb_expire_sweep_errors_total",
            "counter",
            "Sweeps that failed, and keys a sweep could not remove.",
            expiry.errors,
        );
        let transactions = self.transaction_stats();
        metric(
            &mut out,
            "diskdb_transactions_executed_total",
            "counter",
            "EXECs that ran their commands and wrote their changes.",
            transactions.executed,
        );
        metric(
            &mut out,
            "diskdb_transaction_commands_executed_total",
            "counter",
            "Commands run inside transactions.",
            transactions.commands,
        );
        metric(
            &mut out,
            "diskdb_transactions_aborted_by_watch_total",
            "counter",
            "EXECs that ran nothing because a watched key had been written.",
            transactions.aborted_by_watch,
        );
        metric(
            &mut out,
            "diskdb_transactions_discarded_by_errors_total",
            "counter",
            "EXECs answered EXECABORT because a command could not be queued.",
            transactions.discarded_by_errors,
        );
        metric(
            &mut out,
            "diskdb_transactions_discarded_total",
            "counter",
            "Transactions dropped by DISCARD or by their connection closing.",
            transactions.discarded,
        );
        metric(
            &mut out,
            "diskdb_transactions_failed_total",
            "counter",
            "EXECs that failed as a whole and wrote nothing.",
            transactions.failed,
        );
        metric(&mut out, "diskdb_watched_keys", "gauge", "Keys watched by at least one connection.", transactions.watched_keys);
        metric(
            &mut out,
            "diskdb_watching_clients",
            "gauge",
            "Connections that watch at least one key.",
            transactions.watching_clients,
        );
        metric(
            &mut out,
            "diskdb_exec_lock_holds_total",
            "counter",
            "Times an EXEC held the exclusive lock, during which no other command ran.",
            transactions.lock_holds,
        );
        metric(
            &mut out,
            "diskdb_exec_lock_hold_seconds_total",
            "counter",
            "Time EXECs held the exclusive lock, all together.",
            seconds(transactions.lock_hold_usec),
        );
        metric(
            &mut out,
            "diskdb_exec_lock_hold_max_seconds",
            "gauge",
            "The longest an EXEC held the exclusive lock since the server started.",
            seconds(transactions.lock_hold_max_usec),
        );
        metric(
            &mut out,
            "diskdb_exec_lock_holds_slow_total",
            "counter",
            "Times an EXEC held the exclusive lock for at least the slow-log threshold (DISKDB_SLOWLOG_MS).",
            transactions.lock_holds_slow,
        );
        metric(
            &mut out,
            "diskdb_auth_timeout_connections_total",
            "counter",
            "Connections closed because they had not authenticated by the deadline (DISKDB_AUTH_TIMEOUT).",
            self.auth_timeouts(),
        );
        metric(
            &mut out,
            "diskdb_rejected_http_requests_total",
            "counter",
            "Connections closed because they sent an HTTP request to the database port.",
            self.rejected_http_requests(),
        );
        if let Some(keys) = expiry.keys_with_expiry {
            metric(
                &mut out,
                "diskdb_keys_with_expiry_at_last_pass",
                "gauge",
                "Keys with an expiry time that the sweeper's last complete walk left behind. Absent until a walk has completed.",
                keys,
            );
        }

        if let Some(wal) = &storage.wal_sync {
            metric(
                &mut out,
                "diskdb_wal_last_sync_timestamp_seconds",
                "gauge",
                "When the background thread last synced the write-ahead log (everysec mode); 0 if it has not yet.",
                format!("{}.{:03}", wal.last_sync_unix_ms / 1000, wal.last_sync_unix_ms % 1000),
            );
            metric(
                &mut out,
                "diskdb_wal_unsynced_writes",
                "gauge",
                "1 if writes are waiting for the next write-ahead log sync, else 0.",
                u8::from(wal.unsynced_writes),
            );
            metric(&mut out, "diskdb_wal_syncs_total", "counter", "Write-ahead log syncs by the background thread.", wal.syncs);
            metric(&mut out, "diskdb_wal_sync_failures_total", "counter", "Write-ahead log syncs that failed.", wal.failures);
        }
        if let Some(backup) = &storage.backup {
            metric(
                &mut out,
                "diskdb_last_backup_timestamp_seconds",
                "gauge",
                "When the last successful BACKUP finished; 0 if there was none since the start.",
                backup.last_success_unix,
            );
            metric(
                &mut out,
                "diskdb_last_backup_success",
                "gauge",
                "1 if the last BACKUP succeeded or none was taken, 0 if it failed.",
                u8::from(backup.last_ok != Some(false)),
            );
            metric(&mut out, "diskdb_backups_total", "counter", "Backups completed.", backup.completed);
            metric(&mut out, "diskdb_backup_failures_total", "counter", "Backups that failed.", backup.failed);
        }
        for gauge in &storage.gauges {
            metric(&mut out, &format!("diskdb_{}", gauge.name), "gauge", gauge.help, gauge.value);
        }
        out
    }
}

/// Microseconds as a decimal number of seconds.
fn seconds(micros: u64) -> String {
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.2}{}", value, UNITS[unit])
}

fn unix_now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// The histogram bucket of a command that took `micros`: the number of
/// bits of `micros`, so that bucket `i` is "less than 2^i microseconds".
#[inline]
fn latency_bucket(micros: u64) -> usize {
    ((u64::BITS - micros.leading_zeros()) as usize).min(LATENCY_BUCKETS - 1)
}

/// Counts a connection as open until dropped.
pub(crate) struct ConnectedGuard(std::sync::Arc<Metrics>);

impl Drop for ConnectedGuard {
    fn drop(&mut self) {
        self.0.connected.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The first arguments of a request, cut short, in a buffer that lives on
/// the stack: what a slow-log entry shows of a command. Filled by
/// [`Request::visit_args`] without allocating.
pub(crate) struct ArgSummary {
    bytes: [u8; SUMMARY_BYTES],
    used: usize,
    /// For each argument kept: where it starts in `bytes`, how many of its
    /// bytes were kept, and how long it is.
    args: [(u16, u16, usize); SUMMARY_ARGS],
    count: usize,
    /// Arguments that were not kept at all.
    skipped: usize,
}

impl ArgSummary {
    fn new() -> Self {
        Self { bytes: [0; SUMMARY_BYTES], used: 0, args: [(0, 0, 0); SUMMARY_ARGS], count: 0, skipped: 0 }
    }

    fn keep(&mut self, prefix: &[u8], full_len: usize) {
        let start = self.used;
        self.bytes[start..start + prefix.len()].copy_from_slice(prefix);
        self.used += prefix.len();
        self.args[self.count] = (start as u16, prefix.len() as u16, full_len);
        self.count += 1;
    }

    /// How many bytes of the next argument there is room for.
    fn room(&self) -> usize {
        SUMMARY_ARG_BYTES.min(SUMMARY_BYTES - self.used)
    }

    /// The arguments as a slow-log entry lists them. An argument that was
    /// cut short ends in `... (N more bytes)`, and arguments that were left
    /// out are summed up in a last `... (N more arguments)`, as Redis does.
    fn to_args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(self.count + 1);
        for &(start, kept, full_len) in &self.args[..self.count] {
            let (start, kept) = (start as usize, kept as usize);
            let mut text = String::from_utf8_lossy(&self.bytes[start..start + kept]).into_owned();
            if full_len > kept {
                let _ = write!(text, "... ({} more bytes)", full_len - kept);
            }
            args.push(text);
        }
        if self.skipped > 0 {
            args.push(format!("... ({} more arguments)", self.skipped));
        }
        args
    }
}

impl ArgSink for ArgSummary {
    fn wants_text(&self) -> bool {
        self.count < SUMMARY_ARGS
    }

    fn text(&mut self, arg: &str) {
        if !self.wants_text() {
            self.skipped += 1;
            return;
        }
        let mut keep = arg.len().min(self.room());
        while !arg.is_char_boundary(keep) {
            keep -= 1;
        }
        self.keep(&arg.as_bytes()[..keep], arg.len());
    }

    fn display(&mut self, arg: &dyn fmt::Display) {
        if !self.wants_text() {
            self.skipped += 1;
            return;
        }
        /// Keeps the first bytes of what is written to it, and counts all.
        struct Clip {
            bytes: [u8; SUMMARY_ARG_BYTES],
            kept: usize,
            total: usize,
        }
        impl fmt::Write for Clip {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                self.total += text.len();
                let mut take = text.len().min(SUMMARY_ARG_BYTES - self.kept);
                while !text.is_char_boundary(take) {
                    take -= 1;
                }
                self.bytes[self.kept..self.kept + take].copy_from_slice(&text.as_bytes()[..take]);
                self.kept += take;
                Ok(())
            }
        }
        let mut clip = Clip { bytes: [0; SUMMARY_ARG_BYTES], kept: 0, total: 0 };
        let _ = write!(clip, "{}", arg);
        let keep = clip.kept.min(self.room());
        self.keep(&clip.bytes[..keep], clip.total);
    }

    fn skipped(&mut self, count: usize) {
        self.skipped += count;
    }
}

/// The resident set size of this process, if the platform tells.
pub fn resident_memory_bytes() -> Option<u64> {
    resident_memory::bytes()
}

#[cfg(target_os = "linux")]
mod resident_memory {
    pub(super) fn bytes() -> Option<u64> {
        // "VmRSS:      1234 kB"
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
        let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        Some(kilobytes * 1024)
    }
}

#[cfg(target_os = "macos")]
mod resident_memory {
    /// `struct mach_task_basic_info` of `<mach/task_info.h>`, which is
    /// declared under `#pragma pack(4)`.
    #[repr(C, packed(4))]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: [i32; 2],
        system_time: [i32; 2],
        policy: i32,
        suspend_count: i32,
    }

    const MACH_TASK_BASIC_INFO: u32 = 20;
    const KERN_SUCCESS: i32 = 0;

    extern "C" {
        static mach_task_self_: u32;
        fn task_info(target_task: u32, flavor: u32, task_info_out: *mut i32, task_info_out_count: *mut u32) -> i32;
    }

    pub(super) fn bytes() -> Option<u64> {
        let mut info = std::mem::MaybeUninit::<MachTaskBasicInfo>::zeroed();
        // The size of the structure in 32-bit words, as the call wants it.
        let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<i32>()) as u32;
        // SAFETY: `info` is a writable buffer of `count` words, which is
        // what `task_info` fills for this flavor, and the port of the
        // current task is always valid.
        let status = unsafe { task_info(mach_task_self_, MACH_TASK_BASIC_INFO, info.as_mut_ptr().cast(), &mut count) };
        if status != KERN_SUCCESS {
            return None;
        }
        // SAFETY: the call succeeded, so the structure is initialised; it
        // was zeroed before in any case.
        let info = unsafe { info.assume_init() };
        Some(info.resident_size)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod resident_memory {
    pub(super) fn bytes() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Password;

    fn summary(request: &Request) -> Vec<String> {
        let mut summary = ArgSummary::new();
        request.visit_args(false, &mut summary);
        summary.to_args()
    }

    #[test]
    fn latency_buckets_are_powers_of_two() {
        assert_eq!(latency_bucket(0), 0);
        assert_eq!(latency_bucket(1), 1);
        assert_eq!(latency_bucket(2), 2);
        assert_eq!(latency_bucket(3), 2);
        assert_eq!(latency_bucket(4), 3);
        assert_eq!(latency_bucket(1023), 10);
        assert_eq!(latency_bucket(1024), 11);
        assert_eq!(latency_bucket(u64::MAX), LATENCY_BUCKETS - 1);
        // Every duration lies below the bound of its bucket.
        for micros in [0u64, 1, 7, 8, 999, 65_535, 65_536, 30_000_000] {
            let bucket = latency_bucket(micros);
            assert!(micros < 1 << bucket, "{}", micros);
        }
    }

    #[test]
    fn quantiles_are_bucket_bounds() {
        let metrics = Metrics::new();
        assert_eq!(metrics.latency_quantile_usec(0.5), 0);
        for _ in 0..99 {
            metrics.record(0, Duration::from_micros(5), false, None);
        }
        metrics.record(0, Duration::from_micros(3000), false, None);
        assert_eq!(metrics.latency_quantile_usec(0.5), 8);
        assert_eq!(metrics.latency_quantile_usec(0.99), 8);
        assert_eq!(metrics.latency_quantile_usec(0.999), 4096);
        assert_eq!(metrics.total_commands_processed(), 100);
        assert_eq!(metrics.command_stats("get"), Some((100, 99 * 5 + 3000, 0)));
    }

    #[test]
    fn a_summary_keeps_the_first_arguments_and_cuts_long_ones() {
        let short = Request::Set { key: "k".to_string(), value: "v".to_string() };
        assert_eq!(summary(&short), ["SET", "k", "v"]);

        let long = Request::Set { key: "k".to_string(), value: "é".repeat(100) };
        let args = summary(&long);
        // 64 bytes are 32 two-byte characters; the cut is between characters.
        assert_eq!(args[2], format!("{}... (136 more bytes)", "é".repeat(32)));

        let many = Request::RPush { key: "list".to_string(), values: (0..1000).map(|i| i.to_string()).collect() };
        let args = summary(&many);
        assert_eq!(args.len(), SUMMARY_ARGS + 1);
        assert_eq!(args[..3], ["RPUSH", "list", "0"]);
        assert_eq!(args[SUMMARY_ARGS], "... (994 more arguments)");

        let numbers = Request::LRange { key: "l".to_string(), start: -5, stop: i64::MAX };
        assert_eq!(summary(&numbers), ["LRANGE", "l", "-5", "9223372036854775807"]);
    }

    #[test]
    fn a_summary_never_holds_more_than_its_buffer() {
        let pairs = (0..8).map(|i| (format!("{}{}", i, "f".repeat(200)), "v".repeat(200))).collect();
        let request = Request::HSetMany { key: "k".repeat(300), pairs };
        let args = summary(&request);
        let shown: usize = args.iter().take(SUMMARY_ARGS).map(|arg| arg.split("... (").next().unwrap().len()).sum();
        assert!(shown <= SUMMARY_BYTES, "{}", shown);
        assert_eq!(args[0], "HSET");
        assert!(args[1].starts_with(&"k".repeat(64)) && args[1].ends_with("(236 more bytes)"), "{}", args[1]);
        assert!(args.last().unwrap().ends_with("more arguments)"), "{:?}", args.last());
    }

    #[test]
    fn a_summary_never_holds_a_password() {
        let auth = Request::Auth { username: Some("default".to_string()), password: Password::new("hunter2") };
        assert_eq!(summary(&auth), ["AUTH", "default", "<redacted>"]);
        let hello = Request::Hello { version: Some(2), auth: Some(("default".to_string(), Password::new("hunter2"))) };
        assert_eq!(summary(&hello), ["HELLO", "2", "AUTH", "default", "<redacted>"]);
    }

    #[test]
    fn slow_commands_go_to_a_ring_of_fixed_size() {
        let metrics = Metrics::new();
        metrics.set_slowlog_threshold(Duration::from_millis(1));
        let request = Request::Get { key: "k".to_string() };
        let summary = metrics.summary_of(&request).unwrap();
        metrics.record(0, Duration::from_micros(999), false, Some(&summary));
        assert_eq!(metrics.slowlog_len(), 0);
        for _ in 0..SLOWLOG_CAPACITY + 10 {
            metrics.record(0, Duration::from_micros(1000), false, Some(&summary));
        }
        assert_eq!(metrics.slowlog_len(), SLOWLOG_CAPACITY);
        let entries = metrics.slowlog_entries(Some(2));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, SLOWLOG_CAPACITY as u64 + 9, "newest first");
        assert_eq!(entries[0].args, ["GET", "k"]);
        assert_eq!(entries[0].micros, 1000);
        metrics.slowlog_reset();
        assert_eq!(metrics.slowlog_len(), 0);
        metrics.record(0, Duration::from_secs(1), false, Some(&summary));
        assert_eq!(metrics.slowlog_entries(None)[0].id, SLOWLOG_CAPACITY as u64 + 10, "IDs go on after a reset");

        // Off: nothing is summarised and nothing is kept.
        metrics.set_slowlog_threshold(Duration::ZERO);
        assert!(metrics.summary_of(&request).is_none());
        metrics.record(0, Duration::from_secs(1), false, Some(&summary));
        assert_eq!(metrics.slowlog_len(), 1);
    }

    #[test]
    fn the_resident_set_size_is_known_on_the_platforms_that_tell() {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let bytes = resident_memory_bytes().expect("no resident set size");
            assert!(bytes > 1024 * 1024 && bytes < 1 << 40, "{}", bytes);
        }
    }

    #[test]
    fn every_command_has_a_name_that_matches_its_first_argument() {
        let key = || "k".to_string();
        let requests = [
            Request::Get { key: key() },
            Request::SetWith {
                key: key(),
                value: key(),
                condition: None,
                get: true,
                expiry: crate::protocol::SetExpiry::At(crate::protocol::ExpireTime::seconds(5)),
            },
            Request::SetEx { key: key(), value: key(), time: crate::protocol::ExpireTime::seconds(5) },
            Request::SetEx { key: key(), value: key(), time: crate::protocol::ExpireTime::millis(5) },
            Request::GetEx { key: key(), expiry: Some(crate::protocol::GetExpiry::Persist) },
            Request::GetDel { key: key() },
            Request::Expire {
                key: key(),
                time: crate::protocol::ExpireTime::seconds(5),
                flags: crate::protocol::ExpireFlags::NONE,
            },
            Request::Expire {
                key: key(),
                time: crate::protocol::ExpireTime::millis(5),
                flags: crate::protocol::ExpireFlags::NONE,
            },
            Request::Expire {
                key: key(),
                time: crate::protocol::ExpireTime::at_seconds(5),
                flags: crate::protocol::ExpireFlags::NONE,
            },
            Request::Expire {
                key: key(),
                time: crate::protocol::ExpireTime::at_millis(5),
                flags: crate::protocol::ExpireFlags { xx: true, gt: true, ..crate::protocol::ExpireFlags::NONE },
            },
            Request::Ttl { key: key(), kind: crate::protocol::TtlKind::Ttl },
            Request::Ttl { key: key(), kind: crate::protocol::TtlKind::PTtl },
            Request::Ttl { key: key(), kind: crate::protocol::TtlKind::ExpireTime },
            Request::Ttl { key: key(), kind: crate::protocol::TtlKind::PExpireTime },
            Request::Persist { key: key() },
            Request::SetNx { key: key(), value: key() },
            Request::MSet { pairs: vec![(key(), key())] },
            Request::HSetMany { key: key(), pairs: vec![(key(), key())] },
            Request::HMGet { key: key(), fields: vec![key()] },
            Request::XRangeEntries { key: key(), start: key(), end: key(), count: Some(1) },
            Request::JsonGet { key: key(), path: key() },
            Request::DbSize,
            Request::InfoSection { section: key() },
            Request::Slowlog { action: SlowlogAction::Get { count: Some(3) } },
            Request::CommandInfo { args: vec![] },
            Request::Multi,
            Request::Exec,
            Request::Discard,
            Request::Watch { keys: vec![key()] },
            Request::Unwatch,
            Request::Scan { cursor: 7, pattern: Some(key()), count: Some(3), key_type: Some(crate::keyscan::KeyType::ZSet) },
            Request::Keys { pattern: key() },
            Request::GetRange { key: key(), start: 0, end: -1 },
            Request::LIndex { key: key(), index: 0 },
            Request::LTrim { key: key(), start: 0, stop: -1 },
            Request::HIncrBy { key: key(), field: key(), delta: 1 },
            Request::HKeys { key: key() },
            Request::HVals { key: key() },
            Request::ZIncrBy { key: key(), delta: 1.5, member: key() },
            Request::ZRevRange { key: key(), start: 0, stop: -1, with_scores: true },
            Request::ZRangeByScore {
                key: key(),
                range: crate::protocol::ScoreRange::ALL,
                with_scores: true,
                limit: Some(crate::protocol::RangeLimit { offset: 0, count: 1 }),
                rev: false,
            },
            Request::ZRangeByScore {
                key: key(),
                range: crate::protocol::ScoreRange::ALL,
                with_scores: false,
                limit: None,
                rev: true,
            },
            Request::ZCount { key: key(), range: crate::protocol::ScoreRange::ALL },
            Request::ZRank { key: key(), member: key() },
            Request::XRevRange { key: key(), end: key(), start: key(), count: Some(1) },
            Request::XRevRangeEntries { key: key(), end: key(), start: key(), count: None },
            Request::Unlink { keys: vec![key()] },
        ];
        for request in requests {
            let mut args: Vec<String> = Vec::new();
            request.visit_args(false, &mut args);
            assert_eq!(args[0].to_ascii_lowercase(), request.command_name(), "{:?}", request);
        }
        assert_eq!(COMMAND_NAMES[COMMAND_COUNT - 1], "unlink");
        assert_eq!(COMMAND_NAMES[crate::protocol::EXEC_COMMAND_ID], "exec");
        let mut names = COMMAND_NAMES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COMMAND_COUNT, "a command name is listed twice");
    }
}
