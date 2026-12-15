//! A clock that does not advance while the consumer is not polling the turn
//! stream.
//!
//! Engine-owned timers (turn deadline, stall timeout, tool timeout) measure
//! active time. The stream adapter records the pause between yielding an item
//! and the next `poll_next`; the clock subtracts that pause from the wall
//! clock so consumer processing does not count toward turn timeouts.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// Largest timeout we arm; prevents instant overflow on absurd budgets.
const MAX_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

#[derive(Clone)]
pub(crate) struct ActiveClock {
    origin: Instant,
    paused: Arc<Mutex<Duration>>,
}

impl ActiveClock {
    pub(crate) fn new() -> Self {
        Self {
            origin: Instant::now(),
            paused: Arc::new(Mutex::new(Duration::ZERO)),
        }
    }

    pub(crate) fn add_pause(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if let Ok(mut paused) = self.paused.lock() {
            *paused = paused.saturating_add(duration);
        }
    }

    pub(crate) fn paused(&self) -> Duration {
        self.paused.lock().map_or(Duration::ZERO, |guard| *guard)
    }

    pub(crate) fn active_elapsed(&self) -> Duration {
        self.origin.elapsed().saturating_sub(self.paused())
    }

    /// A deadline expressed as active time since this clock started.
    pub(crate) fn deadline_after(&self, budget: Duration) -> Duration {
        self.active_elapsed().saturating_add(budget)
    }

    /// The wall-clock instant matching `deadline` in active time.
    pub(crate) fn wall_instant(&self, deadline: Duration) -> Instant {
        let total = deadline.min(MAX_TIMEOUT).saturating_add(self.paused());
        self.origin
            .checked_add(total)
            .unwrap_or_else(|| self.origin + MAX_TIMEOUT)
    }
}

/// The inner future did not finish within its active-time budget.
#[derive(Debug)]
pub(crate) struct Elapsed;

/// Runs `future` under an active-time budget.
pub(crate) struct ActiveTimeout<F> {
    future: Pin<Box<F>>,
    clock: ActiveClock,
    deadline: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    armed_paused: Duration,
}

/// Waits for `future` with a budget measured from now in active time.
pub(crate) fn active_timeout<F: Future>(
    clock: &ActiveClock,
    budget: Duration,
    future: F,
) -> ActiveTimeout<F> {
    let deadline = clock.deadline_after(budget);
    ActiveTimeout::at(clock, deadline, future)
}

/// Waits for `future` until an absolute active-time deadline.
pub(crate) fn active_timeout_at<F: Future>(
    clock: &ActiveClock,
    deadline: Duration,
    future: F,
) -> ActiveTimeout<F> {
    ActiveTimeout::at(clock, deadline, future)
}

impl<F: Future> ActiveTimeout<F> {
    fn at(clock: &ActiveClock, deadline: Duration, future: F) -> Self {
        let paused = clock.paused();
        let wall = clock.wall_instant(deadline);
        let sleep = Box::pin(tokio::time::sleep_until(tokio::time::Instant::from_std(
            wall,
        )));
        Self {
            future: Box::pin(future),
            clock: clock.clone(),
            deadline,
            sleep,
            armed_paused: paused,
        }
    }
}

impl<F: Future> Future for ActiveTimeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(value) = self.future.as_mut().poll(cx) {
            return Poll::Ready(Ok(value));
        }
        let paused = self.clock.paused();
        if paused != self.armed_paused {
            let wall = self.clock.wall_instant(self.deadline);
            self.sleep
                .as_mut()
                .reset(tokio::time::Instant::from_std(wall));
            self.armed_paused = paused;
        }
        if self.sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(Elapsed));
        }
        Poll::Pending
    }
}
