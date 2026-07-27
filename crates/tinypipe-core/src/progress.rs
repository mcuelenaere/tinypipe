//! Live progress for in-flight transfers.
//!
//! Deliberately **not** part of `AgentStateView`. That view is a push channel:
//! every change bumps a version and wakes every observer parked in
//! `Agent::wait_for_state`. Progress changes once per ~63 KiB frame, so routing
//! it through there would wake the UI thousands of times during one large file
//! and drown out the state transitions those waiters actually care about.
//!
//! Instead this is a small shared map the streaming tasks overwrite in place
//! (so a slow reader coalesces naturally onto the latest value) and the UI
//! samples on its own cadence — a progress bar redrawing at 30 Hz has no use
//! for 4 000 updates a second. Entries appear when a transfer starts and are
//! removed when it ends, so the snapshot is exactly "what is moving right now".

use std::collections::HashMap;
use std::sync::Mutex;

/// Which way bytes are moving, from this agent's point of view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// We are receiving (a pasted clipboard item, a dropped file).
    Inbound,
    /// We are sending (the peer pulled something we offered).
    Outbound,
}

impl Direction {
    /// Stable lower-case name, for FFI bridges and logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inbound => "inbound",
            Self::Outbound => "outbound",
        }
    }
}

/// One transfer's progress. `done` and `total` are **uncompressed** bytes, so
/// the fraction matches what the user thinks they're moving rather than
/// whatever the codec achieved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamProgress {
    pub stream_id: u32,
    pub direction: Direction,
    /// What's moving: a file name, or the MIME type of a content form.
    pub label: String,
    pub done: u64,
    /// `0` when the size isn't known up front, in which case a UI should show an
    /// indeterminate indicator rather than computing a fraction.
    pub total: u64,
}

impl StreamProgress {
    /// Completed fraction in `0.0..=1.0`, or `None` when `total` is unknown.
    pub fn fraction(&self) -> Option<f64> {
        if self.total == 0 {
            return None;
        }
        Some((self.done.min(self.total) as f64) / (self.total as f64))
    }
}

/// Progress for every in-flight transfer. Cloneable via `Arc`; the agent holds
/// one and hands it to each session's streaming engine.
#[derive(Default, Debug)]
pub struct Transfers {
    inner: Mutex<HashMap<u32, StreamProgress>>,
}

impl Transfers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything currently in flight, ordered by `stream_id` so a UI list
    /// doesn't reshuffle between samples.
    pub fn snapshot(&self) -> Vec<StreamProgress> {
        let mut out: Vec<StreamProgress> = self.inner.lock().unwrap().values().cloned().collect();
        out.sort_by_key(|p| p.stream_id);
        out
    }

    /// Register a transfer that's starting.
    pub(crate) fn begin(&self, stream_id: u32, direction: Direction, label: String, total: u64) {
        self.inner.lock().unwrap().insert(
            stream_id,
            StreamProgress {
                stream_id,
                direction,
                label,
                done: 0,
                total,
            },
        );
    }

    /// Update the byte count. Overwrites in place — the point of the map is that
    /// a reader always sees the latest value and never a backlog.
    pub(crate) fn advance(&self, stream_id: u32, done: u64) {
        if let Some(p) = self.inner.lock().unwrap().get_mut(&stream_id) {
            p.done = done;
        }
    }

    /// Forget a transfer that ended, however it ended.
    pub(crate) fn finish(&self, stream_id: u32) {
        self.inner.lock().unwrap().remove(&stream_id);
    }

    /// Drop everything — a disconnect or a fresh `Hello`, where every in-flight
    /// transfer has just been aborted.
    pub(crate) fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_ordered_and_reflects_the_latest_value() {
        let t = Transfers::new();
        t.begin(7, Direction::Inbound, "b.bin".into(), 100);
        t.begin(3, Direction::Outbound, "a.txt".into(), 50);
        t.advance(7, 10);
        t.advance(7, 60); // coalesces onto the latest

        let snap = t.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].stream_id, 3, "ordered by stream_id");
        assert_eq!(snap[1].stream_id, 7);
        assert_eq!(snap[1].done, 60);
        assert_eq!(snap[1].direction, Direction::Inbound);
    }

    #[test]
    fn finished_and_cleared_transfers_leave_the_snapshot() {
        let t = Transfers::new();
        t.begin(1, Direction::Inbound, "x".into(), 10);
        t.begin(2, Direction::Inbound, "y".into(), 10);
        t.finish(1);
        assert_eq!(t.snapshot().len(), 1);
        t.clear();
        assert!(t.snapshot().is_empty());
    }

    /// Advancing a stream that already finished must not resurrect it.
    #[test]
    fn advance_after_finish_is_a_no_op() {
        let t = Transfers::new();
        t.begin(1, Direction::Inbound, "x".into(), 10);
        t.finish(1);
        t.advance(1, 5);
        assert!(t.snapshot().is_empty());
    }

    #[test]
    fn fraction_handles_unknown_and_overshoot() {
        let mut p = StreamProgress {
            stream_id: 1,
            direction: Direction::Inbound,
            label: "x".into(),
            done: 0,
            total: 0,
        };
        assert_eq!(p.fraction(), None, "unknown total is indeterminate");
        p.total = 200;
        p.done = 50;
        assert_eq!(p.fraction(), Some(0.25));
        // A sender that overshoots its declared size must not report >100%.
        p.done = 500;
        assert_eq!(p.fraction(), Some(1.0));
    }
}
