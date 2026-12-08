//! Frame types and the single-slot, latest-frame-wins handoff primitive.
//!
//! Zero-latency rule: producers never queue. Each stage holds exactly one
//! slot; a new frame overwrites whatever the consumer has not yet taken.
//! Stale frames are dropped, never buffered.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Raw bytes straight off a V4L2 MMAP buffer, plus the capture timestamp used
/// to measure end-to-end latency.
pub struct RawFrame {
    pub data: Vec<u8>,
    pub fourcc: [u8; 4],
    pub width: u32,
    pub height: u32,
    pub captured: Instant,
    /// Monotonic capture sequence; lets a multi-threaded decoder publish only
    /// strictly-newer frames so an out-of-order slow decode never replaces a
    /// fresher one.
    pub seq: u64,
}

/// Decoded RGBA ready for GPU upload. `captured` is carried through from the
/// raw frame so the UI can compute capture->display latency.
pub struct DecodedFrame {
    pub rgba: Vec<u8>, // width*height*4
    pub width: u32,
    pub height: u32,
    pub captured: Instant,
    pub seq: u64,
}

/// A one-slot mailbox: `put` replaces the current value (latest wins), takers
/// get the newest value or nothing. Backed by a Condvar so blocking takers
/// sleep instead of busy-looping.
pub struct LatestSlot<T> {
    inner: Mutex<Option<T>>,
    cv: Condvar,
    closed: Mutex<bool>,
}

impl<T> LatestSlot<T> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
            cv: Condvar::new(),
            closed: Mutex::new(false),
        })
    }

    /// Store `value`, dropping any previous unread value. Wakes one waiter.
    pub fn put(&self, value: T) {
        let mut guard = self.inner.lock().unwrap();
        *guard = Some(value); // old value dropped here -> latest-frame-wins
        self.cv.notify_one();
    }

    /// Non-blocking take of the latest value, if any. Used by the UI thread.
    pub fn try_take(&self) -> Option<T> {
        self.inner.lock().unwrap().take()
    }

    /// Block until a value is available or the slot is closed or `timeout`
    /// elapses. Used by the decode thread so it idles without spinning.
    pub fn take_blocking(&self, timeout: Duration) -> Option<T> {
        let mut guard = self.inner.lock().unwrap();
        if guard.is_some() {
            return guard.take();
        }
        if *self.closed.lock().unwrap() {
            return None;
        }
        let (mut guard2, _) = self.cv.wait_timeout(guard, timeout).unwrap();
        guard2.take()
    }

    /// Wake all waiters so threads can observe a shutdown flag and exit.
    pub fn close(&self) {
        *self.closed.lock().unwrap() = true;
        self.cv.notify_all();
    }
}
