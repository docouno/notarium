//! Process-wide counters for the isolated, single-writer storage benchmark.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[derive(Clone, Copy, Debug)]
pub enum Guard {
    Folders,
    Classes,
    Depth,
}

static CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static NANOS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

impl Guard {
    pub(super) fn start(self) -> Timer {
        Timer(self, Instant::now())
    }

    /// Read and reset calls and elapsed nanoseconds between commands. This
    /// requires a quiescent writer, after its durable receipt or refusal.
    pub fn take(self) -> (u64, u64) {
        (
            CALLS[self as usize].swap(0, Ordering::Relaxed),
            NANOS[self as usize].swap(0, Ordering::Relaxed),
        )
    }
}

pub(super) struct Timer(Guard, Instant);

impl Drop for Timer {
    fn drop(&mut self) {
        let ns = u64::try_from(self.1.elapsed().as_nanos()).unwrap_or(u64::MAX);
        CALLS[self.0 as usize].fetch_add(1, Ordering::Relaxed);
        NANOS[self.0 as usize].fetch_add(ns, Ordering::Relaxed);
    }
}
