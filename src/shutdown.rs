//! Graceful shutdown plumbing shared by `Server` and `OptimizedServer`.
//!
//! The accept loop owns a [`ShutdownTrigger`]; every connection task holds a
//! [`ShutdownSignal`] and checks it only while it is waiting for input, so a
//! command that is executing is never cancelled by the signal.

use crate::error::Result;
use crate::storage::Storage;
use log::{error, info, warn};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Create a connected trigger and signal.
pub fn channel() -> (ShutdownTrigger, ShutdownSignal) {
    let (sender, receiver) = watch::channel(false);
    (ShutdownTrigger { sender }, ShutdownSignal { receiver })
}

/// The sending half: tells every [`ShutdownSignal`] cloned from its pair to stop.
#[derive(Debug)]
pub struct ShutdownTrigger {
    sender: watch::Sender<bool>,
}

impl ShutdownTrigger {
    /// Ask every holder of the signal to stop. Calling it again does nothing.
    pub fn trigger(&self) {
        self.sender.send_replace(true);
    }
}

/// The receiving half, one clone per connection.
#[derive(Debug, Clone)]
pub struct ShutdownSignal {
    receiver: watch::Receiver<bool>,
}

impl ShutdownSignal {
    /// A signal that never fires, for callers that have no shutdown to offer.
    pub fn never() -> Self {
        // With the sender gone the value stays `false` and `triggered` never
        // resolves.
        channel().1
    }

    /// True once shutdown has been requested.
    pub fn is_triggered(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Resolve once shutdown has been requested. If the trigger is dropped
    /// without firing, this never resolves. Cancel safe.
    pub async fn triggered(&mut self) {
        if self.receiver.wait_for(|stop| *stop).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Stop the connection tasks in `tasks` and then flush `storage`.
///
/// Fires `trigger`, waits up to `grace` for the tasks to end on their own,
/// aborts the rest, and finally forces everything written so far to disk.
/// The caller must already have closed its listener.
pub(crate) async fn finish(
    trigger: &ShutdownTrigger,
    tasks: &mut JoinSet<()>,
    grace: Duration,
    storage: &dyn Storage,
) -> Result<()> {
    info!("Shutting down: waiting up to {:?} for {} connection(s)", grace, tasks.len());
    let aborted = stop_tasks(trigger, tasks, grace).await;
    if aborted > 0 {
        warn!("Shutdown grace period of {:?} expired: aborted {} connection(s)", grace, aborted);
    }

    if let Err(e) = storage.flush().await {
        error!("Failed to flush storage during shutdown: {}", e);
        return Err(e);
    }
    info!("Shutdown complete");
    Ok(())
}

/// Fire `trigger`, wait up to `grace` for every task to end, then abort the
/// ones still running and wait for them to be dropped. Returns how many were
/// aborted.
async fn stop_tasks(trigger: &ShutdownTrigger, tasks: &mut JoinSet<()>, grace: Duration) -> usize {
    trigger.trigger();

    let all_done = async {
        while tasks.join_next().await.is_some() {}
    };
    if tokio::time::timeout(grace, all_done).await.is_ok() {
        return 0;
    }

    tasks.abort_all();
    let mut aborted = 0;
    while let Some(result) = tasks.join_next().await {
        // A task that finished between the deadline and the abort is not
        // counted.
        if matches!(result, Err(e) if e.is_cancelled()) {
            aborted += 1;
        }
    }
    aborted
}

/// Test reader for the connection loops: the first read delivers `data` and
/// fires the trigger in the same poll, and every later read waits forever.
/// A serve loop given this reader has therefore received all of `data`
/// before it can observe the shutdown, and can only return by observing it.
#[cfg(test)]
pub(crate) struct DataThenShutdown {
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) trigger: ShutdownTrigger,
}

#[cfg(test)]
impl tokio::io::AsyncRead for DataThenShutdown {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.data.take() {
            Some(data) => {
                assert!(data.len() <= buf.remaining(), "test data must fit in one read");
                buf.put_slice(&data);
                self.trigger.trigger();
                std::task::Poll::Ready(Ok(()))
            }
            None => std::task::Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signal_fires_for_every_clone_and_stays_fired() {
        let (trigger, mut first) = channel();
        let mut second = first.clone();
        assert!(!first.is_triggered());

        trigger.trigger();
        first.triggered().await;
        second.triggered().await;
        // A clone made afterwards, and a second wait, see it too.
        let mut late = first.clone();
        late.triggered().await;
        first.triggered().await;
        assert!(late.is_triggered());
    }

    #[tokio::test]
    async fn dropped_trigger_and_never_do_not_fire() {
        let (trigger, mut signal) = channel();
        drop(trigger);
        let mut never = ShutdownSignal::never();

        // `biased` polls the signals first, so reaching the last branch
        // proves both were pending.
        tokio::select! {
            biased;
            _ = signal.triggered() => panic!("fired after the trigger was dropped"),
            _ = never.triggered() => panic!("never() fired"),
            _ = std::future::ready(()) => {}
        }
        assert!(!signal.is_triggered());
    }

    #[tokio::test]
    async fn tasks_that_observe_the_signal_are_not_aborted() {
        let (trigger, signal) = channel();
        let mut tasks = JoinSet::new();
        for _ in 0..3 {
            let mut signal = signal.clone();
            tasks.spawn(async move { signal.triggered().await });
        }

        // The grace period is only reached if a task ignores the signal.
        let aborted = stop_tasks(&trigger, &mut tasks, Duration::from_secs(3600)).await;
        assert_eq!(aborted, 0);
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn tasks_still_running_after_the_grace_period_are_aborted() {
        let (trigger, _signal) = channel();
        let mut tasks = JoinSet::new();
        // These never finish, so the outcome does not depend on timing.
        for _ in 0..2 {
            tasks.spawn(std::future::pending::<()>());
        }

        let aborted = stop_tasks(&trigger, &mut tasks, Duration::from_millis(50)).await;
        assert_eq!(aborted, 2);
        assert!(tasks.is_empty());
    }
}
