//! A latest-value-only slot between pipeline stages.
//!
//! This is the core of the low-latency design: a producer never blocks and
//! never builds a queue. Publishing a new value replaces an unconsumed one,
//! so the consumer always works on the freshest frame and stale frames are
//! dropped (and counted) instead of adding latency. That mirrors upstream
//! scrcpy's frame buffer/regulator behaviour: decode every packet (P-frames
//! depend on their predecessors), but only ever *present* the newest frame.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

struct State<T> {
    value: Option<T>,
    closed: bool,
    published: u64,
    dropped: u64,
}

pub struct LatestSlot<T> {
    state: Mutex<State<T>>,
    ready: Condvar,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                value: None,
                closed: false,
                published: 0,
                dropped: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// Publish `value`, replacing any unconsumed value.
    ///
    /// Returns the replaced value (if any) so the caller can recycle its
    /// buffers instead of dropping them. After [`close`](Self::close) the
    /// value is handed straight back.
    pub fn publish(&self, value: T) -> Option<T> {
        let mut state = self.lock();
        if state.closed {
            return Some(value);
        }
        state.published += 1;
        let replaced = state.value.replace(value);
        if replaced.is_some() {
            state.dropped += 1;
        }
        drop(state);
        self.ready.notify_one();
        replaced
    }

    /// Take the current value, waiting up to `timeout` for one to appear.
    ///
    /// Returns `None` on timeout, or immediately once the slot is closed and
    /// empty. A value published before closing is still delivered.
    pub fn take_timeout(&self, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if let Some(value) = state.value.take() {
                return Some(value);
            }
            if state.closed {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    /// Mark the slot closed and wake any waiter. Idempotent.
    pub fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Values that were replaced before a consumer took them.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    #[allow(dead_code)] // used by tests/benches
    pub fn published(&self) -> u64 {
        self.lock().published
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn consumer_gets_only_the_newest_value() {
        let slot = LatestSlot::new();
        assert!(slot.publish(1).is_none());
        assert_eq!(slot.publish(2), Some(1));
        assert_eq!(slot.publish(3), Some(2));
        assert_eq!(slot.take_timeout(Duration::ZERO), Some(3));
        assert_eq!(slot.take_timeout(Duration::ZERO), None);
        assert_eq!(slot.published(), 3);
        assert_eq!(slot.dropped(), 2);
    }

    #[test]
    fn take_times_out_when_empty() {
        let slot = LatestSlot::<u32>::new();
        let start = Instant::now();
        assert_eq!(slot.take_timeout(Duration::from_millis(30)), None);
        assert!(start.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn close_wakes_a_waiter_and_rejects_new_values() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let waiter = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || slot.take_timeout(Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(20));
        slot.close();
        assert_eq!(waiter.join().unwrap(), None);
        assert!(slot.is_closed());
        // Handed back for recycling instead of being queued.
        assert_eq!(slot.publish(7), Some(7));
    }

    #[test]
    fn value_published_before_close_is_still_delivered() {
        let slot = LatestSlot::new();
        slot.publish(42);
        slot.close();
        assert_eq!(slot.take_timeout(Duration::ZERO), Some(42));
        assert_eq!(slot.take_timeout(Duration::ZERO), None);
    }
}
