//! The background removal of expired keys.
//!
//! An expired key is invisible to every command from the moment its time
//! is reached, whether or not anything removes it. The sweeper is what
//! gives its disk space back: a task that wakes at a fixed interval, looks
//! at the next few keys of a walk over the whole database, and deletes the
//! ones that have expired ([`CommandExecutor::sweep_expired`]). There is no
//! index of expiry times; a write that sets one costs nothing extra, and
//! the price is that an expired key stays on disk until the walk comes
//! round to it.
//!
//! # The clock guard
//!
//! Hiding an expired key is undone when a wrong clock is put right.
//! Deleting it is not, and the sweeper is the only part of the server that
//! deletes because of what the clock says. A system clock that jumps
//! forward (a bad time server, an operator's typo, a virtual machine
//! resumed with a stale clock source) would make it delete keys that have
//! not expired.
//!
//! So the sweeper compares the system clock with a monotonic one, which
//! counts time and cannot be set ([`ClockGuard`]). If, since the last
//! sweep, the system clock has moved forward by more than
//! [`SweeperSettings::max_clock_jump`] beyond the time that has really
//! passed, the sweep is skipped and an error is logged. It stays skipped
//! while the clock stays ahead, for [`SweeperSettings::clock_hold`]: time
//! for the clock to be corrected, or for an operator to stop the server.
//! When the clock comes back, sweeping resumes at once. When the hold has
//! passed and the clock is still ahead, the new time is taken to be the
//! right one (the old one was behind, or the machine slept) and sweeping
//! resumes with it.
//!
//! A clock that jumps backward needs no guard: fewer keys look expired,
//! and nothing is deleted that should not be.

use crate::commands::CommandExecutor;
use crate::config::Config;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The default of `DISKDB_EXPIRE_SWEEP_INTERVAL_MS`.
pub const DEFAULT_SWEEP_INTERVAL_MS: u64 = 100;
/// The default of `DISKDB_EXPIRE_SWEEP_BUDGET`.
pub const DEFAULT_SWEEP_BUDGET: usize = 1000;
/// The default of `DISKDB_EXPIRE_CLOCK_JUMP_MS`.
pub const DEFAULT_MAX_CLOCK_JUMP_MS: u64 = 10_000;
/// The default of `DISKDB_EXPIRE_CLOCK_HOLD_SECS`.
pub const DEFAULT_CLOCK_HOLD_SECS: u64 = 300;

/// How the sweeper runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweeperSettings {
    /// The time between two sweeps. Zero means no sweeper.
    pub interval: Duration,
    /// How many keys one sweep looks at. Zero means no sweeper.
    pub budget: usize,
    /// The sweep is skipped when the system clock has moved forward by
    /// more than this beyond the time that passed on the monotonic clock.
    pub max_clock_jump: Duration,
    /// How long sweeps stay skipped after such a jump before the new time
    /// is accepted.
    pub clock_hold: Duration,
}

impl Default for SweeperSettings {
    fn default() -> Self {
        SweeperSettings {
            interval: Duration::from_millis(DEFAULT_SWEEP_INTERVAL_MS),
            budget: DEFAULT_SWEEP_BUDGET,
            max_clock_jump: Duration::from_millis(DEFAULT_MAX_CLOCK_JUMP_MS),
            clock_hold: Duration::from_secs(DEFAULT_CLOCK_HOLD_SECS),
        }
    }
}

impl From<&Config> for SweeperSettings {
    fn from(config: &Config) -> Self {
        SweeperSettings {
            interval: Duration::from_millis(config.expire_sweep_interval_ms),
            budget: config.expire_sweep_budget,
            max_clock_jump: Duration::from_millis(config.expire_clock_jump_ms),
            clock_hold: Duration::from_secs(config.expire_clock_hold_secs),
        }
    }
}

impl SweeperSettings {
    /// False if the settings ask for no sweeper: an interval or a budget
    /// of zero.
    pub fn enabled(&self) -> bool {
        !self.interval.is_zero() && self.budget > 0
    }
}

/// What [`ClockGuard::check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockVerdict {
    /// The system clock moved as the monotonic clock did, or backward.
    Steady,
    /// The system clock is `ahead_ms` further on than the time that has
    /// passed accounts for: nothing may be deleted on its word. `first` is
    /// true for the first such finding of a jump.
    JumpedForward { ahead_ms: u64, first: bool },
    /// The system clock has been `ahead_ms` ahead for the whole hold time,
    /// and is taken to be right from now on.
    Accepted { ahead_ms: u64 },
}

/// Tells a system clock that was set forward from one that merely ran.
///
/// It keeps a pair of readings taken at the same moment, one of the system
/// clock and one of a monotonic clock, and judges each later pair by it:
/// the system clock should have advanced by what the monotonic clock did.
/// After a steady reading the new pair becomes the reference, so slow
/// drift between the two clocks never adds up to a jump.
#[derive(Debug, Clone)]
pub struct ClockGuard {
    max_jump_ms: u64,
    hold: Duration,
    reference_wall_ms: u64,
    reference_monotonic: Duration,
    /// The monotonic time at which the jump in progress was first seen.
    ahead_since: Option<Duration>,
}

impl ClockGuard {
    /// A guard whose reference is the pair `wall_ms` (the system clock, in
    /// milliseconds since 1970) and `monotonic` (a monotonic clock, as the
    /// time since any fixed moment).
    pub fn new(wall_ms: u64, monotonic: Duration, max_jump: Duration, hold: Duration) -> ClockGuard {
        ClockGuard {
            max_jump_ms: u64::try_from(max_jump.as_millis()).unwrap_or(u64::MAX),
            hold,
            reference_wall_ms: wall_ms,
            reference_monotonic: monotonic,
            ahead_since: None,
        }
    }

    /// Judge a new pair of readings.
    pub fn check(&mut self, wall_ms: u64, monotonic: Duration) -> ClockVerdict {
        let passed = monotonic.saturating_sub(self.reference_monotonic);
        let expected = self.reference_wall_ms.saturating_add(u64::try_from(passed.as_millis()).unwrap_or(u64::MAX));
        let ahead_ms = wall_ms.saturating_sub(expected);
        if ahead_ms <= self.max_jump_ms {
            self.ahead_since = None;
            self.refer_to(wall_ms, monotonic);
            return ClockVerdict::Steady;
        }
        match self.ahead_since {
            None => {
                self.ahead_since = Some(monotonic);
                // With no hold time the jump costs this one sweep.
                ClockVerdict::JumpedForward { ahead_ms, first: true }
            }
            Some(since) if monotonic.saturating_sub(since) >= self.hold => {
                self.ahead_since = None;
                self.refer_to(wall_ms, monotonic);
                ClockVerdict::Accepted { ahead_ms }
            }
            Some(_) => ClockVerdict::JumpedForward { ahead_ms, first: false },
        }
    }

    fn refer_to(&mut self, wall_ms: u64, monotonic: Duration) {
        self.reference_wall_ms = wall_ms;
        self.reference_monotonic = monotonic;
    }
}

/// What one turn of the sweeper did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepTurn {
    /// The keys were looked at.
    Swept(crate::commands::SweepReport),
    /// Nothing was looked at: the system clock had jumped forward.
    SkippedForTheClock,
    /// The sweep failed; the error is logged.
    Failed,
}

/// The sweeper without its timer: each call of [`SweepLoop::turn`] is what
/// the background task does when it wakes. Tests drive it directly, with a
/// clock and a monotonic time of their own.
pub struct SweepLoop {
    executor: Arc<CommandExecutor>,
    settings: SweeperSettings,
    guard: ClockGuard,
    /// True after a failed sweep, so that a failure that repeats on every
    /// turn is logged once.
    failing: bool,
}

impl SweepLoop {
    /// A sweeper for `executor`, which takes the time from the executor's
    /// clock. `monotonic` is the reading of the monotonic clock now.
    pub fn new(executor: Arc<CommandExecutor>, settings: SweeperSettings, monotonic: Duration) -> SweepLoop {
        let guard =
            ClockGuard::new(executor.clock().now_ms(), monotonic, settings.max_clock_jump, settings.clock_hold);
        SweepLoop { executor, settings, guard, failing: false }
    }

    /// One sweep, unless the clock guard refuses it. `monotonic` is the
    /// reading of the monotonic clock now, on the scale of the one given
    /// to [`SweepLoop::new`].
    pub async fn turn(&mut self, monotonic: Duration) -> SweepTurn {
        let metrics = self.executor.metrics();
        match self.guard.check(self.executor.clock().now_ms(), monotonic) {
            ClockVerdict::Steady => {}
            ClockVerdict::JumpedForward { ahead_ms, first } => {
                metrics.sweep_skipped_for_the_clock();
                if first {
                    log::error!(
                        "The system clock jumped forward by {} ms more than the time that has passed. Expired keys \
                         are not being removed, because keys that have not expired would be removed with them. \
                         If the clock is corrected, removal resumes; if it still shows this time in {} s, the time \
                         is accepted and removal resumes (DISKDB_EXPIRE_CLOCK_JUMP_MS, DISKDB_EXPIRE_CLOCK_HOLD_SECS).",
                        ahead_ms,
                        self.settings.clock_hold.as_secs()
                    );
                }
                return SweepTurn::SkippedForTheClock;
            }
            ClockVerdict::Accepted { ahead_ms } => {
                log::warn!(
                    "The system clock has stayed {} ms ahead for {} s: its time is accepted, and expired keys are \
                     removed again",
                    ahead_ms,
                    self.settings.clock_hold.as_secs()
                );
            }
        }
        match self.executor.sweep_expired(self.settings.budget).await {
            Ok(report) => {
                self.failing = false;
                SweepTurn::Swept(report)
            }
            Err(error) => {
                metrics.sweep_failed();
                if !self.failing {
                    log::error!("Removing expired keys failed (this is logged once until it works again): {}", error);
                }
                self.failing = true;
                SweepTurn::Failed
            }
        }
    }
}

/// The background task that removes expired keys. See the [module](self).
pub struct Sweeper {
    executor: Arc<CommandExecutor>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl Sweeper {
    /// Start a sweeper for `executor` on the current Tokio runtime. `None`
    /// if the settings ask for none, or if the executor has one already
    /// (two servers that share an executor share its sweeper).
    pub fn start(executor: Arc<CommandExecutor>, settings: SweeperSettings) -> Option<Sweeper> {
        if !settings.enabled() {
            log::info!("Expired keys are not removed in the background (the sweeper is turned off)");
            return None;
        }
        if !executor.claim_sweeper() {
            return None;
        }
        executor.metrics().set_sweeper(settings.interval, settings.budget);
        let (stop, mut stopped) = watch::channel(false);
        let started = Instant::now();
        let mut sweep = SweepLoop::new(executor.clone(), settings, Duration::ZERO);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    _ = tokio::time::sleep(settings.interval) => {}
                }
                // A sweep is not cut short: a removal in progress is one
                // batch, and the next key is not begun once stopped.
                sweep.turn(started.elapsed()).await;
                if *stopped.borrow() {
                    break;
                }
            }
        });
        Some(Sweeper { executor, stop, task: Some(task) })
    }

    /// Stop the sweeper and wait until it has: the sweep in progress, if
    /// any, finishes first.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.released();
    }

    fn released(&self) {
        self.executor.metrics().set_sweeper(Duration::ZERO, 0);
        self.executor.release_sweeper();
    }
}

impl Drop for Sweeper {
    fn drop(&mut self) {
        // Dropped without `stop`: the task is told to end and ends at its
        // next wake; it is not waited for.
        if let Some(task) = self.task.take() {
            let _ = self.stop.send(true);
            drop(task);
            self.released();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_secs(300);
    const JUMP: Duration = Duration::from_secs(10);

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_clock_that_runs_is_steady_and_drift_does_not_add_up() {
        let mut guard = ClockGuard::new(1_000_000, secs(0), JUMP, HOLD);
        // Each second the system clock gains 9 more: within the bound
        // every time, 900 seconds ahead in all after 100 readings.
        let mut wall = 1_000_000;
        for second in 1..=100 {
            wall += 10_000;
            assert_eq!(guard.check(wall, secs(second)), ClockVerdict::Steady, "second {}", second);
        }
        // Exactly at the bound is still steady; one millisecond more is not.
        assert_eq!(guard.check(wall + 11_000, secs(101)), ClockVerdict::Steady);
        assert_eq!(
            guard.check(wall + 11_000 + 11_001, secs(102)),
            ClockVerdict::JumpedForward { ahead_ms: 10_001, first: true }
        );
    }

    #[test]
    fn a_backward_jump_is_steady_and_becomes_the_reference() {
        let mut guard = ClockGuard::new(5_000_000, secs(0), JUMP, HOLD);
        assert_eq!(guard.check(1_000_000, secs(1)), ClockVerdict::Steady);
        // Judged from the new, earlier time: going back up is a jump.
        assert_eq!(guard.check(5_002_000, secs(2)), ClockVerdict::JumpedForward { ahead_ms: 4_001_000, first: true });
    }

    #[test]
    fn a_forward_jump_is_refused_until_the_clock_comes_back() {
        let mut guard = ClockGuard::new(1_000_000, secs(0), JUMP, HOLD);
        let hour = 3_600_000;
        assert_eq!(guard.check(1_001_000 + hour, secs(1)), ClockVerdict::JumpedForward { ahead_ms: hour, first: true });
        for second in 2..=200 {
            assert_eq!(
                guard.check(1_000_000 + second * 1000 + hour, secs(second)),
                ClockVerdict::JumpedForward { ahead_ms: hour, first: false }
            );
        }
        // Corrected: steady at once, and a later jump is a first again.
        assert_eq!(guard.check(1_201_000, secs(201)), ClockVerdict::Steady);
        assert_eq!(guard.check(1_202_000 + hour, secs(202)), ClockVerdict::JumpedForward { ahead_ms: hour, first: true });
    }

    #[test]
    fn a_forward_jump_that_lasts_the_hold_time_is_accepted() {
        let mut guard = ClockGuard::new(1_000_000, secs(0), JUMP, HOLD);
        let hour = 3_600_000;
        let wall = |second: u64| 1_000_000 + second * 1000 + hour;
        assert_eq!(guard.check(wall(1), secs(1)), ClockVerdict::JumpedForward { ahead_ms: hour, first: true });
        assert_eq!(guard.check(wall(300), secs(300)), ClockVerdict::JumpedForward { ahead_ms: hour, first: false });
        assert_eq!(guard.check(wall(301), secs(301)), ClockVerdict::Accepted { ahead_ms: hour });
        assert_eq!(guard.check(wall(302), secs(302)), ClockVerdict::Steady);
    }

    #[test]
    fn with_no_hold_time_a_jump_costs_one_sweep() {
        let mut guard = ClockGuard::new(1_000_000, secs(0), JUMP, Duration::ZERO);
        assert!(matches!(guard.check(9_000_000, secs(1)), ClockVerdict::JumpedForward { first: true, .. }));
        assert!(matches!(guard.check(9_001_000, secs(2)), ClockVerdict::Accepted { .. }));
        assert_eq!(guard.check(9_002_000, secs(3)), ClockVerdict::Steady);
    }

    #[test]
    fn settings_with_a_zero_turn_the_sweeper_off() {
        assert!(SweeperSettings::default().enabled());
        assert!(!SweeperSettings { interval: Duration::ZERO, ..SweeperSettings::default() }.enabled());
        assert!(!SweeperSettings { budget: 0, ..SweeperSettings::default() }.enabled());
    }
}
