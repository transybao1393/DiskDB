//! Keeps the async runtime serving connections while one of its worker
//! threads is blocked.
//!
//! Commands are executed on the runtime's worker threads, and a command
//! can block its thread: a write waits in the operating system while the
//! disk is busy, a read waits for a block that is not cached. The other
//! worker threads are free, but the multi-threaded Tokio scheduler gives
//! them nothing to do on its own: the worker that was waiting for socket
//! events is the one that went on to run the command, the others sleep
//! until a running worker wakes them, and until the blocked one returns no
//! thread polls the sockets. Every connection then waits for the one
//! blocked command, `PING` included.
//!
//! [`RuntimeWatch`] is a thread outside the runtime that, while any command
//! is executing, hands the runtime an empty task once a millisecond. That
//! wakes a sleeping worker if none is awake; the worker runs the task,
//! takes over the tasks queued behind the blocked worker and goes back to
//! waiting for socket events. A blocked command thus delays the other
//! connections by about a millisecond at most, as long as one worker
//! thread is free.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{JoinHandle, Thread};
use std::time::Duration;
use tokio::runtime::{Handle, RuntimeFlavor};

/// How often the runtime is nudged while commands are executing.
const BUSY_INTERVAL: Duration = Duration::from_millis(1);
/// How often the watch looks for executing commands after
/// [`IDLE_AFTER_TICKS`] ticks without any.
const IDLE_INTERVAL: Duration = Duration::from_millis(5);
const IDLE_AFTER_TICKS: u32 = 1000;

/// The watch thread of one serving server. Dropping it stops the thread.
pub(crate) struct RuntimeWatch {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RuntimeWatch {
    /// Watch the runtime this is called on, for as long as the returned
    /// value lives. `executing` is the number of commands in progress.
    ///
    /// Returns `None` on a single-threaded runtime, where a blocked thread
    /// leaves no other to wake, and when the thread cannot be started: the
    /// server works without it.
    pub(crate) fn start(executing: Arc<AtomicUsize>) -> Option<Self> {
        let runtime = Handle::try_current().ok()?;
        if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("diskdb-watch".to_string())
            .spawn(move || {
                let mut idle_ticks = 0u32;
                loop {
                    std::thread::park_timeout(if idle_ticks < IDLE_AFTER_TICKS { BUSY_INTERVAL } else { IDLE_INTERVAL });
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    if executing.load(Ordering::Relaxed) > 0 {
                        idle_ticks = 0;
                        // A task queued from outside the runtime wakes a
                        // sleeping worker unless one is already looking
                        // for work.
                        drop(runtime.spawn(async {}));
                    } else {
                        idle_ticks = idle_ticks.saturating_add(1);
                    }
                }
            })
            .ok()?;
        Some(Self { stop, thread: Some(thread) })
    }

    fn thread(&self) -> Option<&Thread> {
        self.thread.as_ref().map(JoinHandle::thread)
    }
}

impl Drop for RuntimeWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Not joined: this may run on a runtime thread, and the watch
        // thread touches nothing that needs it gone.
        if let Some(thread) = self.thread() {
            thread.unpark();
        }
    }
}
